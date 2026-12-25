//! A pipe-backed outgoing video source for RingRTC.
//!
//! Reads raw I420 (`yuv420p`) video frames over a Unix domain stream socket
//! and pushes them into RingRTC's [`VideoSource`], allowing headless /
//! server applications (e.g. IP cameras, doorbells, synthetic generators) to
//! send live video in a 1:1 call without a physical camera device.
//!
//! ## Stream contract
//!
//! A Unix `SOCK_STREAM` socket accepts one peer at a time and carries packed
//! raw I420 frames of fixed byte length `width * height * 3 / 2`:
//!
//! * Y plane: `width * height` bytes
//! * U plane: `(width / 2) * (height / 2)` bytes
//! * V plane: `(width / 2) * (height / 2)` bytes
//!
//! This device is the socket *listener*; the external process connects to it.
//! While the call is not yet connected, received frames are discarded so the
//! encoder does not spin before media is active.

use std::{
    io::{ErrorKind, Read},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Result, bail};
use log::{debug, error, info, warn};
use ringrtc::webrtc::media::{VideoFrame, VideoPixelFormat, VideoSource};

/// Compute the byte size of one tightly packed I420 (`yuv420p`) frame.
///
/// Both dimensions must be non-zero and even.
pub fn i420_frame_len(width: u32, height: u32) -> Result<usize> {
    if width == 0 || height == 0 {
        bail!("video dimensions must be non-zero (got {}x{})", width, height);
    }
    if width % 2 != 0 || height % 2 != 0 {
        bail!(
            "I420 video dimensions must be even (got {}x{})",
            width,
            height
        );
    }
    let y = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow::anyhow!("video frame size overflow"))?;
    let uv = y / 4;
    Ok(y + uv * 2)
}

/// Owns the listening Unix socket and reader thread for outgoing pipe video.
pub struct PipeVideoSender {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PipeVideoSender {
    /// Bind `socket_path` and spawn the frame-reader thread.
    ///
    /// Frames are only pushed into `video_source` while `active` is `true`
    /// (typically set once the call reaches `Connected`). `peer_connected` is
    /// updated whenever a frame producer connects or disconnects so the main
    /// loop can advertise `SenderStatus { video_enabled }` accordingly.
    pub fn new(
        socket_path: PathBuf,
        width: u32,
        height: u32,
        video_source: VideoSource,
        active: Arc<AtomicBool>,
        peer_connected: Arc<AtomicBool>,
    ) -> Result<Self> {
        let frame_len = i420_frame_len(width, height)?;
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;
        info!(
            "pipe video: listening on {} ({}x{} I420, {} bytes/frame)",
            socket_path.display(),
            width,
            height,
            frame_len
        );

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let worker = thread::spawn(move || {
            run_accept_loop(
                listener,
                width,
                height,
                frame_len,
                video_source,
                active,
                peer_connected,
                stop_thread,
            );
        });

        Ok(Self {
            socket_path,
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for PipeVideoSender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take()
            && let Err(e) = handle.join()
        {
            error!("pipe video: reader thread join failed: {:?}", e);
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_accept_loop(
    listener: UnixListener,
    width: u32,
    height: u32,
    frame_len: usize,
    video_source: VideoSource,
    active: Arc<AtomicBool>,
    peer_connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let mut frame_buf = vec![0u8; frame_len];
    let mut frames_pushed: u64 = 0;

    while !stop.load(Ordering::SeqCst) {
        let mut peer = match listener.accept() {
            Ok((stream, _addr)) => stream,
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) => {
                warn!("pipe video: accept failed: {}", e);
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };

        if let Err(e) = peer.set_nonblocking(false) {
            warn!("pipe video: failed to set blocking mode: {}", e);
        }
        let _ = peer.set_read_timeout(Some(Duration::from_millis(200)));
        info!("pipe video: peer connected");
        peer_connected.store(true, Ordering::SeqCst);

        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            match read_frame(&mut peer, &mut frame_buf, &stop) {
                Ok(true) => {
                    if active.load(Ordering::SeqCst) {
                        let frame = VideoFrame::copy_from_slice(
                            width,
                            height,
                            VideoPixelFormat::I420,
                            &frame_buf,
                        );
                        video_source.push_frame(frame);
                        frames_pushed += 1;
                        if frames_pushed == 1 || frames_pushed % 150 == 0 {
                            debug!("pipe video: pushed {} frames", frames_pushed);
                        }
                    }
                }
                Ok(false) => {
                    info!("pipe video: peer disconnected (pushed {} frames)", frames_pushed);
                    break;
                }
                Err(e) => {
                    warn!("pipe video: read failed: {}", e);
                    break;
                }
            }
        }

        peer_connected.store(false, Ordering::SeqCst);
    }
}

/// Read exactly `buf.len()` bytes from `stream`, checking `stop` on timeouts.
///
/// Returns `Ok(true)` for a complete frame, `Ok(false)` on clean EOF or stop.
fn read_frame(stream: &mut UnixStream, buf: &mut [u8], stop: &AtomicBool) -> std::io::Result<bool> {
    let mut offset = 0;
    while offset < buf.len() {
        if stop.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match stream.read(&mut buf[offset..]) {
            Ok(0) => return Ok(false),
            Ok(n) => offset += n,
            Err(ref e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i420_frame_len_valid() {
        assert_eq!(i420_frame_len(640, 360).unwrap(), 640 * 360 * 3 / 2);
        assert_eq!(i420_frame_len(320, 240).unwrap(), 115_200);
        assert_eq!(i420_frame_len(2, 2).unwrap(), 6);
    }

    #[test]
    fn i420_frame_len_rejects_invalid() {
        assert!(i420_frame_len(0, 360).is_err());
        assert!(i420_frame_len(640, 0).is_err());
        assert!(i420_frame_len(641, 360).is_err());
        assert!(i420_frame_len(640, 361).is_err());
    }
}
