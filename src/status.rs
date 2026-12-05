//! `wldk status`: what a session runs, its screen, what it takes GPU
//! buffers on, and who is attached.

use crate::app;
use crate::session::{self, Paths};
use crate::wl;
use anyhow::{bail, Context, Result};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_output;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_manager_v1::ZwlrOutputManagerV1;

pub fn run(name: &str) -> Result<()> {
    let paths = Paths::new(name)?;
    let Some(r) = session::find(&paths) else {
        bail!("session {name} is not running")
    };
    let up = session::started(&paths)
        .map(|t| format!(", up {}", since(t)))
        .unwrap_or_default();
    println!("session   {name}, pid {}{up}", r.pid);
    let argv: Vec<_> = r
        .command
        .argv
        .iter()
        .map(|a| session::sh_quote(a))
        .collect();
    println!("command   {}", argv.join(" "));
    if let Some(d) = &r.display {
        println!("x11       {d}");
    }
    let ((w, h), scale, dmabuf) = query(&r.socket)?;
    println!("screen    {w}x{h}, scale {scale}");
    match dmabuf {
        Some(dev) => println!("dmabuf    {}", device(dev)),
        None => println!("dmabuf    none (shared memory only)"),
    }
    let attached = session::attached(&paths);
    if attached.is_empty() {
        println!("attached  no");
    }
    for (pid, t) in attached {
        println!("attached  pid {pid}, for {}", since(t));
    }
    if let Some(logs) = paths.wldk_log().parent() {
        println!("logs      {}", logs.display());
    }
    Ok(())
}

/// The screen's size in pixels and scale, and the device linux-dmabuf
/// names, if the monitor offers it.
fn query(socket: &Path) -> Result<((i32, i32), f64, Option<u64>)> {
    let conn = app::connect(socket)?;
    let (globals, mut queue) = registry_queue_init::<wl::State>(&conn)?;
    let qh = queue.handle();
    let mut st = wl::State::default();
    let _output: wl_output::WlOutput = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no output")?;
    let _manager: ZwlrOutputManagerV1 = globals
        .bind(&qh, 4..=4, ())
        .context("the virtual monitor offers no wlr-output-management 4")?;
    if let Ok(dmabuf) = globals.bind::<ZwpLinuxDmabufV1, _, _>(&qh, 4..=5, ()) {
        dmabuf.get_default_feedback(&qh, ());
    }
    // The head, and then its properties.
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?;
    let size = st.output_size.context("the virtual monitor has no mode")?;
    let scale = st.head.as_ref().map_or(1.0, |h| h.scale);
    Ok((size, scale, st.dmabuf_device))
}

/// The node of device `dev`, and what kind it is (see the monitor's gpu.rs).
fn device(dev: u64) -> String {
    let nodes = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .chain([PathBuf::from("/dev/udmabuf")]);
    for p in nodes {
        if std::fs::metadata(&p).is_ok_and(|m| m.rdev() == dev) {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            let kind = if name.starts_with("renderD") {
                "GPU"
            } else if name.starts_with("card") {
                "display only"
            } else {
                "memory"
            };
            return format!("{} ({kind})", p.display());
        }
    }
    format!(
        "device {}:{}",
        rustix::fs::major(dev),
        rustix::fs::minor(dev)
    )
}

/// How long ago `t` was.
fn since(t: SystemTime) -> String {
    span(
        SystemTime::now()
            .duration_since(t)
            .unwrap_or_default()
            .as_secs(),
    )
}

fn span(s: u64) -> String {
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86400 => format!("{}h {}m", s / 3600, s / 60 % 60),
        _ => format!("{}d {}h", s / 86400, s / 3600 % 24),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans() {
        assert_eq!(span(0), "0s");
        assert_eq!(span(59), "59s");
        assert_eq!(span(61), "1m 1s");
        assert_eq!(span(2 * 3600 + 13 * 60 + 5), "2h 13m");
        assert_eq!(span(3 * 86400 + 4 * 3600 + 59), "3d 4h");
    }
}
