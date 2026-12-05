//! `wldk screenshot`: the session's screen as a PNG, once it stops changing.
//!
//! The first copy comes at once. Each later one is a copy with damage, which
//! the monitor answers only when something changed, so the screen has
//! settled when one goes unanswered for the settle time. A copy waiting also
//! lets clients draw: in a detached session they wait for their frame
//! callback, and the first copy may show them a frame behind.

use crate::app;
use crate::render::Frame;
use crate::wl::{self, CapState, ShmBuffer};
use anyhow::{bail, Context, Result};
use rustix::event::{poll, PollFd, PollFlags};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm};
use wayland_client::EventQueue;
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;

/// The screen of the monitor on `socket` as a PNG, once nothing changed for
/// `settle`, or after `timeout` as it then is; and whether it settled.
pub fn run(socket: &Path, settle: Duration, timeout: Duration) -> Result<(Vec<u8>, bool)> {
    let conn = app::connect(socket)?;
    let (globals, mut queue) = registry_queue_init::<wl::State>(&conn)?;
    let qh = queue.handle();
    let mut st = wl::State::default();
    let output: wl_output::WlOutput = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no output")?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no wl_shm")?;
    let screencopy: ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 3..=3, ())
        .context("the virtual monitor offers no wlr-screencopy 3")?;

    let deadline = Instant::now() + timeout;
    let mut buf: Option<ShmBuffer> = None;
    // When the buffer last got a whole picture: None until it has one.
    let mut changed: Option<Instant> = None;
    let mut failures = 0;
    let settled = loop {
        let frame = screencopy.capture_output(0, &output, &qh, ());
        st.cap = wl::Capture {
            frame: Some(frame.clone()),
            state: CapState::Negotiating,
            ..Default::default()
        };
        let until = match changed {
            Some(t) => (t + settle).min(deadline),
            None => deadline,
        };
        wait(&mut queue, &mut st, until, |c| {
            c.buffer_done || c.state == CapState::Failed
        })?;
        if st.cap.buffer_done && st.cap.state != CapState::Failed {
            let (w, h, stride) = st
                .cap
                .buffer
                .context("the virtual monitor offered no XRGB8888 buffer")?;
            if !buf.as_ref().is_some_and(|b| b.matches(w, h, stride)) {
                buf = Some(ShmBuffer::new(&shm, &qh, w, h, stride)?);
                changed = None;
            }
            let buffer = &buf.as_ref().expect("just set").buffer;
            // A new buffer needs a whole picture, now; then only changes.
            if changed.is_some() {
                frame.copy_with_damage(buffer);
            } else {
                frame.copy(buffer);
            }
            wait(&mut queue, &mut st, until, |c| {
                matches!(c.state, CapState::Ready | CapState::Failed)
            })?;
        }
        frame.destroy();
        match st.cap.state {
            CapState::Ready => changed = Some(Instant::now()),
            CapState::Failed => {
                // The output was resized meanwhile: ask again.
                failures += 1;
                if failures > 100 {
                    bail!("screen capture keeps failing");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {}
        }
        let now = Instant::now();
        match changed {
            Some(t) if now >= t + settle => break true,
            Some(_) if now >= deadline => break false,
            None if now >= deadline => {
                bail!("the virtual monitor sent no picture within {timeout:?}")
            }
            _ => {}
        }
    };
    st.cap = wl::Capture::default();
    // The monitor writes the buffer only while a copy is pending; this makes
    // sure it has seen the last one go.
    queue.roundtrip(&mut st)?;
    let b = buf.as_ref().expect("settled on a picture");
    let frame = Frame {
        width: b.width,
        height: b.height,
        stride: b.stride as usize,
        data: b.data(),
    };
    Ok((png(&frame)?, settled))
}

/// Read events until `done` holds, or until `until`.
fn wait(
    queue: &mut EventQueue<wl::State>,
    st: &mut wl::State,
    until: Instant,
    done: impl Fn(&wl::Capture) -> bool,
) -> Result<()> {
    loop {
        queue.dispatch_pending(st)?;
        let left = until.saturating_duration_since(Instant::now());
        if done(&st.cap) || left.is_zero() {
            return Ok(());
        }
        queue.flush()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let readable = {
            let fd = guard.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            match poll(&mut fds, Some(&app::timespec(left))) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            !fds[0].revents().is_empty()
        };
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => bail!("lost the virtual monitor: {e}"),
            }
        }
    }
}

/// A frame as an RGB PNG, rows unfiltered.
fn png(f: &Frame) -> Result<Vec<u8>> {
    let (w, h) = (f.width as usize, f.height as usize);
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut row = Vec::with_capacity(1 + w * 3);
    for line in f.data.chunks(f.stride).take(h) {
        row.clear();
        row.push(0); // filter type: none
        for p in line[..w * 4].as_chunks::<4>().0 {
            row.extend_from_slice(&[p[2], p[1], p[0]]);
        }
        z.write_all(&row)?;
    }
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&f.width.to_be_bytes());
    ihdr.extend_from_slice(&f.height.to_be_bytes());
    // 8 bits a channel, truecolour, deflate, adaptive filtering, no interlace.
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [
        (b"IHDR", ihdr),
        (b"IDAT", z.finish()?),
        (b"IEND", Vec::new()),
    ] {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(&data);
        png.extend_from_slice(kind);
        png.extend_from_slice(&data);
        png.extend_from_slice(&crc.sum().to_be_bytes());
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn png_holds_the_pixels() {
        // 3x2, stride 16: B, G, R, X, and padding that must not show.
        let mut data = vec![0xee; 32];
        for (i, px) in [
            [1, 2, 3],
            [4, 5, 6],
            [7, 8, 9],
            [10, 11, 12],
            [13, 14, 15],
            [16, 17, 18],
        ]
        .iter()
        .enumerate()
        {
            let at = (i / 3) * 16 + (i % 3) * 4;
            data[at..at + 4].copy_from_slice(&[px[2], px[1], px[0], 0]);
        }
        let f = Frame {
            width: 3,
            height: 2,
            stride: 16,
            data: &data,
        };
        let png = png(&f).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut chunks = Vec::new();
        let mut rest = &png[8..];
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            let (kind, body) = (&rest[4..8], &rest[8..8 + len]);
            let mut crc = flate2::Crc::new();
            crc.update(kind);
            crc.update(body);
            assert_eq!(rest[8 + len..12 + len], crc.sum().to_be_bytes());
            chunks.push((kind.to_vec(), body.to_vec()));
            rest = &rest[12 + len..];
        }
        let kinds: Vec<_> = chunks.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(kinds, [b"IHDR", b"IDAT", b"IEND"]);
        assert_eq!(chunks[0].1, [0, 0, 0, 3, 0, 0, 0, 2, 8, 2, 0, 0, 0]);
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&chunks[1].1[..])
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(
            raw,
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 10, 11, 12, 13, 14, 15, 16, 17, 18]
        );
    }
}
