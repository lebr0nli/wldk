//! Frames -> kitty graphics escapes.
//!
//! The picture is cut into tiles of whole cells. Each tile owns one image id
//! for the life of the layout and is retransmitted (`a=T`, same id, same
//! placement id) only when its pixels changed, so a static desktop costs
//! nothing and a one-character change costs one tile.

use base64::Engine;
use rayon::prelude::*;
use std::io::Write;

/// A captured frame, top row first: wl_shm XRGB8888, so B, G, R, X bytes
/// on little endian.
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: usize,
    pub data: &'a [u8],
}

/// Pixels that changed: x, y, width, height.
pub type Damage = (u32, u32, u32, u32);

/// The terminal pane: cells and the pixels they cover.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pane {
    pub cols: u32,
    pub rows: u32,
    pub px_w: u32,
    pub px_h: u32,
}

impl Pane {
    pub fn cell_w(&self) -> f64 {
        self.px_w as f64 / self.cols as f64
    }
    pub fn cell_h(&self) -> f64 {
        self.px_h as f64 / self.rows as f64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub id: u32,
    /// Top-left cell (0-based, absolute in the pane) and size in cells.
    pub col: u32,
    pub row: u32,
    pub cols: u32,
    pub rows: u32,
    /// Source pixel rect [x0, x1) x [y0, y1).
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

/// Where the picture sits in the pane, and how it is cut.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub pane: Pane,
    pub src_w: u32,
    pub src_h: u32,
    /// The picture's box in cells (0-based origin).
    pub box_col: u32,
    pub box_row: u32,
    pub box_cols: u32,
    pub box_rows: u32,
    pub tiles: Vec<Tile>,
}

/// First image id: high enough not to collide with other programs' images.
pub const IMAGE_ID_BASE: u32 = 0x4b57_0000;

impl Layout {
    pub fn new(pane: Pane, src_w: u32, src_h: u32, tile_cols: u32, tile_rows: u32) -> Layout {
        let (cw, ch) = (pane.cell_w(), pane.cell_h());
        let aspect = src_w as f64 / src_h as f64;
        let mut cols = pane.cols;
        let mut rows = (cols as f64 * cw / aspect / ch).round() as u32;
        if rows > pane.rows {
            rows = pane.rows;
            cols = (rows as f64 * ch * aspect / cw).round() as u32;
        }
        let box_cols = cols.clamp(1, pane.cols);
        let box_rows = rows.clamp(1, pane.rows);
        let box_col = (pane.cols - box_cols) / 2;
        let box_row = (pane.rows - box_rows) / 2;
        let (tile_cols, tile_rows) = (tile_cols.max(1), tile_rows.max(1));

        // Cell c of the box starts at source pixel round(c * src / box).
        let sx = |c: u32| (c as u64 * src_w as u64 + box_cols as u64 / 2) / box_cols as u64;
        let sy = |r: u32| (r as u64 * src_h as u64 + box_rows as u64 / 2) / box_rows as u64;
        let mut tiles = Vec::new();
        let mut r = 0;
        while r < box_rows {
            let nr = tile_rows.min(box_rows - r);
            let mut c = 0;
            while c < box_cols {
                let nc = tile_cols.min(box_cols - c);
                let (x0, x1) = (sx(c) as u32, sx(c + nc) as u32);
                let (y0, y1) = (sy(r) as u32, sy(r + nr) as u32);
                // A source smaller than the box leaves some tiles without a
                // pixel of their own: give them one so the image is valid.
                let x1 = x1.max(x0 + 1).min(src_w.max(1));
                let y1 = y1.max(y0 + 1).min(src_h.max(1));
                let x0 = x0.min(x1 - 1);
                let y0 = y0.min(y1 - 1);
                tiles.push(Tile {
                    id: IMAGE_ID_BASE + tiles.len() as u32,
                    col: box_col + c,
                    row: box_row + r,
                    cols: nc,
                    rows: nr,
                    x0,
                    y0,
                    x1,
                    y1,
                });
                c += nc;
            }
            r += nr;
        }
        Layout {
            pane,
            src_w,
            src_h,
            box_col,
            box_row,
            box_cols,
            box_rows,
            tiles,
        }
    }

    /// Pane pixel -> source pixel (clamped into the picture).
    pub fn pane_px_to_src(&self, px: f64, py: f64) -> (u32, u32) {
        let (cw, ch) = (self.pane.cell_w(), self.pane.cell_h());
        let bx = self.box_col as f64 * cw;
        let by = self.box_row as f64 * ch;
        let bw = self.box_cols as f64 * cw;
        let bh = self.box_rows as f64 * ch;
        let fx = ((px - bx) / bw).clamp(0.0, 1.0);
        let fy = ((py - by) / bh).clamp(0.0, 1.0);
        let x = ((fx * self.src_w as f64) as u32).min(self.src_w.saturating_sub(1));
        let y = ((fy * self.src_h as f64) as u32).min(self.src_h.saturating_sub(1));
        (x, y)
    }
}

/// `ESC _ G ... ESC \` that deletes every visible image and frees its data.
pub const DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

pub struct Encoder {
    pub layout: Layout,
    /// What the terminal shows, if it is a whole picture of the source:
    /// tightly packed, as the frame's B, G, R, X bytes. A frame is compared
    /// with it, and it is updated, only where the frame's damage is.
    shown: Option<Vec<u8>>,
    /// Every tile goes out with the next frame (a new layout).
    resend: bool,
    level: u32,
    /// Tiles sent so far (for the stats).
    pub tiles_sent: u64,
}

/// Bytes of one base64 chunk: the protocol caps a chunk at 4096.
const CHUNK: usize = 4096;

impl Encoder {
    pub fn new(layout: Layout, level: u32) -> Encoder {
        Encoder {
            layout,
            shown: None,
            resend: true,
            level,
            tiles_sent: 0,
        }
    }

    pub fn set_layout(&mut self, layout: Layout) {
        if (layout.src_w, layout.src_h) != (self.layout.src_w, self.layout.src_h) {
            self.shown = None;
        }
        self.layout = layout;
        self.resend = true;
    }

    /// Every tile of what is shown, for a repaint after a resize.
    pub fn repaint(&mut self) -> Option<Vec<u8>> {
        self.shown.as_ref()?;
        self.resend = false;
        Some(self.write(&(0..self.layout.tiles.len()).collect::<Vec<_>>()))
    }

    /// Encode the tiles of `frame` that differ from what is shown, looking
    /// only where `damage` says it changed (everywhere if `None`). Returns
    /// `None` when nothing changed. The frame must match the layout's size.
    pub fn encode(&mut self, frame: &Frame, damage: Option<&[Damage]>) -> Option<Vec<u8>> {
        assert_eq!(
            (frame.width, frame.height),
            (self.layout.src_w, self.layout.src_h)
        );
        let fresh = self.shown.is_none();
        if fresh {
            let row = frame.width as usize * 4;
            let mut px = Vec::with_capacity(row * frame.height as usize);
            for y in 0..frame.height as usize {
                px.extend_from_slice(&frame.data[y * frame.stride..y * frame.stride + row]);
            }
            self.shown = Some(px);
        }
        let shown = self.shown.as_mut().expect("set above");
        let mut dirty = Vec::new();
        for (i, t) in self.layout.tiles.iter().enumerate() {
            let touched = damage.is_none_or(|d| d.iter().any(|r| overlaps(r, t)));
            let changed = !fresh && touched && update(shown, frame, t);
            if fresh || self.resend || changed {
                dirty.push(i);
            }
        }
        self.resend = false;
        (!dirty.is_empty()).then(|| self.write(&dirty))
    }

    /// These tiles of what is shown, as escapes.
    fn write(&mut self, tiles: &[usize]) -> Vec<u8> {
        self.tiles_sent += tiles.len() as u64;
        let shown = self.shown.as_ref().expect("something is shown");
        let (width, level) = (self.layout.src_w, self.level);
        let payloads: Vec<String> = tiles
            .par_iter()
            .map(|&i| {
                let rgb = extract_rgb(shown, width, &self.layout.tiles[i]);
                let mut z = flate2::write::ZlibEncoder::new(
                    Vec::with_capacity(rgb.len() / 4),
                    flate2::Compression::new(level),
                );
                z.write_all(&rgb).expect("write to Vec");
                let compressed = z.finish().expect("finish to Vec");
                base64::engine::general_purpose::STANDARD.encode(compressed)
            })
            .collect();
        let total: usize = payloads
            .iter()
            .map(|p| p.len() + p.len() / CHUNK * 16 + 128)
            .sum();
        let mut out = Vec::with_capacity(total + 16);
        out.extend_from_slice(b"\x1b[?2026h");
        for (&i, b64) in tiles.iter().zip(&payloads) {
            write_tile(&mut out, &self.layout.tiles[i], b64);
        }
        out.extend_from_slice(b"\x1b[?2026l");
        out
    }
}

fn write_tile(out: &mut Vec<u8>, t: &Tile, b64: &str) {
    let _ = write!(out, "\x1b[{};{}H", t.row + 1, t.col + 1);
    let bytes = b64.as_bytes();
    let mut chunks = bytes.chunks(CHUNK).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        if first {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=24,o=z,s={},v={},i={},p=1,c={},r={},C=1,q=2,m={};",
                t.x1 - t.x0,
                t.y1 - t.y0,
                t.id,
                t.cols,
                t.rows,
                more
            );
            first = false;
        } else {
            let _ = write!(out, "\x1b_Gm={},q=2;", more);
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
}

fn overlaps(r: &Damage, t: &Tile) -> bool {
    let (x, y, w, h) = *r;
    x < t.x1 && x.saturating_add(w) > t.x0 && y < t.y1 && y.saturating_add(h) > t.y0
}

/// Bring tile `t` of `shown` up to `frame`: whether anything changed.
fn update(shown: &mut [u8], frame: &Frame, t: &Tile) -> bool {
    let row = frame.width as usize * 4;
    let (x0, x1) = (t.x0 as usize * 4, t.x1 as usize * 4);
    let mut changed = false;
    for y in t.y0 as usize..t.y1 as usize {
        let src = &frame.data[y * frame.stride + x0..y * frame.stride + x1];
        let dst = &mut shown[y * row + x0..y * row + x1];
        if src != dst {
            dst.copy_from_slice(src);
            changed = true;
        }
    }
    changed
}

/// Tile `t` of a tightly packed picture, as R, G, B bytes.
fn extract_rgb(px: &[u8], width: u32, t: &Tile) -> Vec<u8> {
    let stride = width as usize * 4;
    let (w, h) = ((t.x1 - t.x0) as usize, (t.y1 - t.y0) as usize);
    let mut out = Vec::with_capacity(w * h * 3);
    for y in t.y0 as usize..t.y1 as usize {
        let row = &px[y * stride + t.x0 as usize * 4..y * stride + t.x1 as usize * 4];
        for p in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[p[2], p[1], p[0]]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn pane(cols: u32, rows: u32, cw: u32, ch: u32) -> Pane {
        Pane {
            cols,
            rows,
            px_w: cols * cw,
            px_h: rows * ch,
        }
    }

    #[test]
    fn exact_fit_is_one_to_one() {
        let l = Layout::new(pane(100, 30, 10, 20), 1000, 600, 8, 4);
        assert_eq!(
            (l.box_col, l.box_row, l.box_cols, l.box_rows),
            (0, 0, 100, 30)
        );
        // 13 tile columns (12 of 8 cells + 1 of 4) x 8 tile rows (7 of 4 + 1 of 2).
        assert_eq!(l.tiles.len(), 13 * 8);
        for t in &l.tiles {
            assert_eq!(t.x1 - t.x0, t.cols * 10);
            assert_eq!(t.y1 - t.y0, t.rows * 20);
        }
    }

    #[test]
    fn tiles_cover_source_without_gaps() {
        for (src_w, src_h) in [(1920, 1080), (1000, 600), (333, 1001), (7, 5)] {
            let l = Layout::new(pane(97, 31, 9, 19), src_w, src_h, 8, 4);
            assert!(l.box_cols <= 97 && l.box_rows <= 31);
            let mut covered = vec![0u8; (src_w * src_h) as usize];
            for t in &l.tiles {
                assert!(t.x0 < t.x1 && t.x1 <= src_w && t.y0 < t.y1 && t.y1 <= src_h);
                for y in t.y0..t.y1 {
                    for x in t.x0..t.x1 {
                        covered[(y * src_w + x) as usize] += 1;
                    }
                }
            }
            if src_w >= l.box_cols && src_h >= l.box_rows {
                assert!(covered.iter().all(|&c| c == 1), "{src_w}x{src_h}");
            }
        }
    }

    #[test]
    fn letterbox_is_centred() {
        // A 4:3 source in a wide pane: full height, centred horizontally.
        let l = Layout::new(pane(200, 50, 10, 20), 800, 600, 8, 4);
        assert_eq!(l.box_rows, 50);
        assert_eq!(l.box_cols, 133);
        assert_eq!(l.box_col, (200 - 133) / 2);
        assert_eq!(l.pane_px_to_src(l.box_col as f64 * 10.0, 0.0), (0, 0));
        assert_eq!(l.pane_px_to_src(0.0, 0.0), (0, 0));
        assert_eq!(l.pane_px_to_src(1e9, 1e9), (799, 599));
    }

    fn decode(out: &[u8]) -> Vec<(u32, Vec<u8>)> {
        // Minimal reassembly of a=T transmissions: (id, decompressed bytes).
        let s = std::str::from_utf8(out).unwrap();
        let mut res = Vec::new();
        let mut cur: Option<(u32, String)> = None;
        for apc in s.split("\x1b_G").skip(1) {
            let body = apc.split("\x1b\\").next().unwrap();
            let (keys, data) = body.split_once(';').unwrap();
            let kv: Vec<(&str, &str)> = keys
                .split(',')
                .map(|k| k.split_once('=').unwrap())
                .collect();
            let get = |k: &str| kv.iter().find(|(a, _)| *a == k).map(|(_, v)| *v);
            if let Some(id) = get("i") {
                cur = Some((id.parse().unwrap(), String::new()));
            }
            cur.as_mut().unwrap().1.push_str(data);
            if get("m") == Some("0") {
                let (id, b64) = cur.take().unwrap();
                let z = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap();
                let mut raw = Vec::new();
                flate2::read::ZlibDecoder::new(&z[..])
                    .read_to_end(&mut raw)
                    .unwrap();
                res.push((id, raw));
            }
        }
        res
    }

    fn f(data: &[u8], stride: usize) -> Frame<'_> {
        Frame {
            width: 160,
            height: 160,
            stride,
            data,
        }
    }

    #[test]
    fn encode_only_dirty_tiles_and_roundtrip() {
        let l = Layout::new(pane(16, 8, 10, 20), 160, 160, 8, 4);
        assert_eq!(l.tiles.len(), 4);
        let mut e = Encoder::new(l, 1);
        // Rows padded past the picture, as a compositor may lay them out.
        let stride = 160 * 4 + 16;
        let mut data: Vec<u8> = (0..160 * stride).map(|i| (i * 7 % 251) as u8).collect();
        let out = e.encode(&f(&data, stride), None).unwrap();
        let tiles = decode(&out);
        assert_eq!(tiles.len(), 4);
        // Tile 0 is the top-left 80x80 block, converted to RGB.
        let (id, raw) = &tiles[0];
        assert_eq!(*id, IMAGE_ID_BASE);
        assert_eq!(raw.len(), 80 * 80 * 3);
        assert_eq!(&raw[..3], &[data[2], data[1], data[0]]);
        // Tile 2 starts on row 80, past each row's padding.
        assert_eq!(
            &tiles[2].1[..3],
            &[
                data[80 * stride + 2],
                data[80 * stride + 1],
                data[80 * stride]
            ]
        );
        // Unchanged frame: nothing.
        assert!(e.encode(&f(&data, stride), None).is_none());
        // Change one pixel in the bottom-right tile: only that one is sent.
        let p = 150 * stride + 150 * 4;
        data[p] ^= 0xff;
        let out = e.encode(&f(&data, stride), None).unwrap();
        let tiles = decode(&out);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].0, IMAGE_ID_BASE + 3);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("\x1b[?2026h\x1b[5;9H\x1b_Ga=T,f=24,o=z,s=80,v=80,i="));
        assert!(s.ends_with("\x1b\\\x1b[?2026l"));
        // Damage says where to look: a change outside it waits, one inside
        // goes, and damage over unchanged pixels sends nothing.
        data[0] ^= 0xff;
        assert!(e
            .encode(&f(&data, stride), Some(&[(100, 100, 10, 10)]))
            .is_none());
        let out = e
            .encode(&f(&data, stride), Some(&[(0, 0, 1, 1), (100, 100, 10, 10)]))
            .unwrap();
        assert_eq!(
            decode(&out).iter().map(|t| t.0).collect::<Vec<_>>(),
            [IMAGE_ID_BASE]
        );
        assert!(e
            .encode(&f(&data, stride), Some(&[(0, 0, 160, 160)]))
            .is_none());
        // A new layout: every tile again, with the next frame or a repaint.
        e.set_layout(Layout::new(pane(16, 8, 10, 20), 160, 160, 4, 4));
        assert_eq!(
            decode(&e.encode(&f(&data, stride), Some(&[])).unwrap()).len(),
            8
        );
        assert!(e.encode(&f(&data, stride), None).is_none());
        e.set_layout(Layout::new(pane(16, 8, 10, 20), 160, 160, 8, 4));
        let tiles = decode(&e.repaint().unwrap());
        assert_eq!(tiles.len(), 4);
        assert_eq!(&tiles[0].1[..3], &[data[2], data[1], data[0]]);
    }

    #[test]
    fn big_tiles_are_chunked() {
        let l = Layout::new(pane(1, 1, 400, 400), 400, 400, 8, 4);
        let mut e = Encoder::new(l, 0); // level 0: stored, so > 4096 bytes
        let data = vec![9; 400 * 400 * 4];
        let f = Frame {
            width: 400,
            height: 400,
            stride: 400 * 4,
            data: &data,
        };
        let out = e.encode(&f, None).unwrap();
        let s = String::from_utf8(out.clone()).unwrap();
        assert!(s.matches("\x1b_Gm=1,q=2;").count() > 10);
        assert_eq!(s.matches("m=0").count(), 1);
        for apc in s.split("\x1b_G").skip(1) {
            let data = apc
                .split(';')
                .nth(1)
                .unwrap()
                .split("\x1b\\")
                .next()
                .unwrap();
            assert!(data.len() <= CHUNK && data.len() % 4 == 0);
        }
        let tiles = decode(&out);
        assert_eq!(tiles[0].1, vec![9; 400 * 400 * 3]);
    }
}
