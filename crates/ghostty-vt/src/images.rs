//! The kitty images a screen shows, as commands that show them on a viewer.

use super::{Terminal, ffi};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::ffi::c_void;
use std::fmt::Write;
use std::ptr;

const TERMINAL_GRAPHICS: i32 = 30;
const GRAPHICS_PLACEMENTS: i32 = 1;
const IMAGE_WIDTH: i32 = 3;
const IMAGE_HEIGHT: i32 = 4;
const IMAGE_FORMAT: i32 = 5;
const IMAGE_DATA: i32 = 7;
const IMAGE_LEN: i32 = 8;
const IMAGE_GENERATION: i32 = 9;
/// Kitty's limit is 4096 bytes of base64 per command.
const CHUNK: usize = 3072;

#[repr(C)]
#[derive(Default)]
struct RenderInfo {
    size: usize,
    pixels: [u32; 2],
    cols: u32,
    rows: u32,
    col: i32,
    row: i32,
    visible: bool,
    source: [u32; 4],
}

unsafe extern "C" {
    fn ghostty_kitty_graphics_get(graphics: *mut c_void, data: i32, out: *mut c_void) -> i32;
    fn ghostty_kitty_graphics_image(graphics: *mut c_void, id: u32) -> *const c_void;
    fn ghostty_kitty_graphics_image_get(image: *const c_void, data: i32, out: *mut c_void) -> i32;
    fn ghostty_kitty_graphics_placement_iterator_new(alloc: *const c_void, out: *mut *mut c_void) -> i32;
    fn ghostty_kitty_graphics_placement_iterator_free(iterator: *mut c_void);
    fn ghostty_kitty_graphics_placement_next(iterator: *mut c_void) -> bool;
    fn ghostty_kitty_graphics_placement_get(iterator: *mut c_void, data: i32, out: *mut c_void) -> i32;
    fn ghostty_kitty_graphics_placement_render_info(
        iterator: *mut c_void,
        image: *const c_void,
        terminal: ffi::Terminal,
        out: *mut RenderInfo,
    ) -> i32;
}

/// Borrowed from the screen: only valid until it changes.
struct Image {
    id: u32,
    width: u32,
    height: u32,
    format: i32,
    generation: u64,
    data: *const u8,
    len: usize,
}

impl Image {
    fn data(&self) -> &[u8] {
        if self.len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(self.data, self.len) } }
    }

    /// A PNG the program named by path; the screen keeps the path.
    fn is_path(&self) -> bool {
        self.format == 2 && !self.data().starts_with(b"\x89PNG")
    }

    fn transmit(&self) -> String {
        let data = self.data();
        let mut out = String::with_capacity(data.len() / 3 * 4 + data.len() / CHUNK * 16 + 256);
        // A delete also ends an upload the viewer has only part of; what follows would join it.
        let _ = write!(out, "\x1b_Ga=d,d=i,i={0},q=2\x1b\\\x1b_Ga=t,q=2,i={0},", self.id);
        let _ = match self.format {
            2 if self.is_path() => write!(out, "f=100,t=f"),
            2 => write!(out, "f=100"),
            format => write!(out, "f={},s={},v={}", if format == 0 { 24 } else { 32 }, self.width, self.height),
        };
        let mut chunks = data.chunks(CHUNK).peekable();
        while let Some(chunk) = chunks.next() {
            out.push_str(if chunks.peek().is_some() { ",m=1;" } else { ",m=0;" });
            STANDARD.encode_string(chunk, &mut out);
            out.push_str("\x1b\\");
            if chunks.peek().is_some() {
                out.push_str("\x1b_Gq=2");
            }
        }
        out
    }
}

struct Placement {
    image: Image,
    direct: bool,
    command: String,
}

impl Terminal {
    /// The newest image from before `age` that the screen shows, with its own age.
    /// Placeholder images count wherever their cells are: programs scroll those themselves.
    pub fn image_before(&self, age: u64) -> Option<(u64, Vec<u8>)> {
        let placements = self.placements();
        let older = placements.iter().map(|p| &p.image).filter(|image| image.generation < age);
        let image = older.max_by_key(|image| image.generation)?;
        let mut out = image.transmit();
        out.extend(placements.iter().filter(|p| p.image.id == image.id).map(|p| p.command.as_str()));
        Some((image.generation, out.into_bytes()))
    }

    /// Puts images back that a viewer still has, after a paint took their places.
    pub fn place_images(&self) -> Vec<u8> {
        self.placements().into_iter().filter(|p| p.direct).flat_map(|p| p.command.into_bytes()).collect()
    }

    fn placements(&self) -> Vec<Placement> {
        let mut out = Vec::new();
        unsafe {
            let mut graphics: *mut c_void = ptr::null_mut();
            ffi::ghostty_terminal_get(self.raw, TERMINAL_GRAPHICS, (&raw mut graphics).cast());
            let mut it = ptr::null_mut();
            if ghostty_kitty_graphics_placement_iterator_new(ptr::null(), &mut it) != ffi::SUCCESS {
                return out;
            }
            ghostty_kitty_graphics_get(graphics, GRAPHICS_PLACEMENTS, (&raw mut it).cast());
            while ghostty_kitty_graphics_placement_next(it) {
                // Indexed as the API numbers them: 1 image, 2 placement (0: none given), 3 virtual, the rest as in `place`.
                let mut fields = [0u32; 13];
                for (data, field) in fields.iter_mut().enumerate().skip(1) {
                    ghostty_kitty_graphics_placement_get(it, data as i32, (&raw mut *field).cast());
                }
                let handle = ghostty_kitty_graphics_image(graphics, fields[1]);
                let mut info = RenderInfo { size: size_of::<RenderInfo>(), ..Default::default() };
                ghostty_kitty_graphics_placement_render_info(it, handle, self.raw, &mut info);
                let image = image(fields[1], handle);
                if let Some(command) = place(&fields, &info, image.is_path()) {
                    out.push(Placement { image, direct: fields[3] == 0, command });
                }
            }
            ghostty_kitty_graphics_placement_iterator_free(it);
        }
        out
    }
}

fn image(id: u32, handle: *const c_void) -> Image {
    let mut image = Image { id, width: 0, height: 0, format: 0, generation: 0, data: ptr::null(), len: 0 };
    let get = |data, out| unsafe { ghostty_kitty_graphics_image_get(handle, data, out) };
    get(IMAGE_WIDTH, (&raw mut image.width).cast());
    get(IMAGE_HEIGHT, (&raw mut image.height).cast());
    get(IMAGE_FORMAT, (&raw mut image.format).cast());
    get(IMAGE_GENERATION, (&raw mut image.generation).cast());
    get(IMAGE_DATA, (&raw mut image.data).cast());
    get(IMAGE_LEN, (&raw mut image.len).cast());
    image
}

/// One placement, where the screen has it now. Nothing for one that is out of view.
fn place(fields: &[u32; 13], info: &RenderInfo, path: bool) -> Option<String> {
    let mut keys = *fields;
    let direct = fields[3] == 0;
    let above = info.row.min(0).unsigned_abs();
    if direct && !info.visible {
        return None;
    }
    if direct && above > 0 {
        // Its top has scrolled away: show the rest. The size of a file named by path isn't known.
        let [x, y, width, height] = info.source;
        let gone = (u64::from(height) * u64::from(above) / u64::from(info.rows)) as u32;
        if path || gone == height {
            return None;
        }
        keys[5..12].copy_from_slice(&[0, x, y + gone, width, height - gone, info.cols, info.rows - above]);
    }
    let mut out = String::new();
    if direct {
        // Without a trace: the cursor, its style and origin mode come back with DECRC.
        let _ = write!(out, "\x1b7\x1b[?6l\x1b[{};{}H", info.row.max(0) + 1, info.col.max(0) + 1);
    }
    let _ = write!(out, "\x1b_Ga=p,q=2,C=1,i={}", fields[1]);
    for (key, value) in ["p", "U", "X", "Y", "x", "y", "w", "h", "c", "r"].iter().zip(&keys[2..12]) {
        if *value > 0 {
            let _ = write!(out, ",{key}={value}");
        }
    }
    let _ = write!(out, ",z={}\x1b\\", fields[12] as i32);
    if direct {
        out.push_str("\x1b8");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a PNG's header is ever read here.
    fn png(width: u32, height: u32) -> String {
        let mut file = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        file.extend([width.to_be_bytes(), height.to_be_bytes()].concat());
        file.resize(5000, 7);
        STANDARD.encode(file)
    }

    /// Everything a viewer would be sent, newest first.
    fn images(screen: &Terminal) -> Vec<String> {
        let mut age = u64::MAX;
        std::iter::from_fn(|| {
            let (at, commands) = screen.image_before(age)?;
            assert!(at < age, "each image goes once");
            age = at;
            Some(String::from_utf8(commands).unwrap())
        })
        .collect()
    }

    fn sorted(mut images: Vec<String>) -> Vec<String> {
        images.sort();
        images
    }

    #[test]
    fn a_viewer_given_the_images_shows_what_the_screen_shows() {
        let mut screen = Terminal::new(80, 24, 1 << 20);
        let (picture, red) = (png(200, 100), "/wAA");
        let path = STANDARD.encode("/tmp/a.png");
        for part in [
            format!("chunked\r\n\x1b_Ga=T,f=100,i=1,c=8,r=4,m=1;{}\x1b\\", &picture[..4096]),
            format!("\x1b_Gm=0;{}\x1b\\", &picture[4096..]),
            // No id, and its size in cells follows from the pixels.
            format!("\r\nanonymous\r\n\x1b_Ga=T,f=100;{picture}\x1b\\"),
            format!("\r\nby number\r\n\x1b_Ga=T,f=24,s=1,v=1,c=2,r=1,I=5,z=-3;{red}\x1b\\"),
            format!("\r\ntwice\r\n\x1b_Ga=t,f=100,i=70000;{picture}\x1b\\"),
            "\x1b_Ga=p,i=70000,p=3,c=2,r=1,x=5,y=6,w=7,h=8,X=2,Y=3,C=1\x1b\\\x1b_Ga=p,i=70000,p=4,c=3,r=1\x1b\\".into(),
            format!("\r\nplaceholder\r\n\x1b_Ga=t,f=100,i=7;{picture}\x1b\\\x1b_Ga=p,U=1,i=7,p=9,c=8,r=3\x1b\\"),
            format!("\x1b_Ga=T,U=1,f=100,t=f,i=8,c=8,r=3;{path}\x1b\\"),
            // Scrolls the first image's top away, and leaves the cursor and pen somewhere of their own.
            "\r\n".repeat(10),
            "\x1b[5;20r\x1b[?6h\x1b[3;4H\x1b[31m".into(),
        ] {
            screen.write(part.as_bytes());
        }
        assert_eq!(images(&screen).len(), 6);
        let oldest = images(&screen).pop().unwrap();
        assert!(
            oldest.ends_with(",y=50,w=200,h=50,c=8,r=2,z=0\x1b\\\x1b8"),
            "half of it is left: {:?}",
            &oldest[oldest.len() - 90..]
        );

        let mut viewer = Terminal::new(80, 24, 1 << 20);
        viewer.write(&screen.paint(0));
        // It joined in the middle of an upload that never ended.
        viewer.write(b"\x1b_Gm=1;AAAA\x1b\\");
        images(&screen).iter().for_each(|image| viewer.write(image.as_bytes()));
        assert_eq!(sorted(images(&viewer)), sorted(images(&screen)));
        assert!(viewer.take_responses().is_empty(), "a program must not get answers to what it didn't send");
        for t in [&mut screen, &mut viewer] {
            t.write(b"here");
        }
        assert_eq!(viewer.screen_rows(), screen.screen_rows());

        // A repaint takes images off a viewer's screen; it still has them.
        viewer.write(&screen.paint(0));
        assert!(images(&viewer).iter().all(|image| image.contains(",U=1")));
        let places = screen.place_images();
        assert!(places.len() < 1000, "without their data: {}", places.len());
        viewer.write(&places);
        assert_eq!(sorted(images(&viewer)), sorted(images(&screen)));
    }

    #[test]
    fn images_the_program_took_away_are_not_sent() {
        let send = |id: u32, size: u32| format!("\x1b_Ga=T,U=1,f=100,i={id},c=2,r=1;{}\x1b\\", png(size, size));
        for (gone, left) in [
            ("\x1b_Ga=d,d=I,i=1\x1b\\", 1),
            ("\x1b_Ga=d,d=R,x=1,y=2\x1b\\", 0),
            ("\x1bc", 0),
            ("\x1b[?1049h", 0),
            ("\x1b[?1049h\x1b[?1049l", 2),
        ] {
            let mut screen = Terminal::new(80, 24, 1 << 20);
            screen.write(format!("{}{}{gone}", send(1, 10), send(2, 20)).as_bytes());
            assert_eq!(images(&screen).len(), left, "{gone:?}");
        }
        let mut screen = Terminal::new(80, 24, 1 << 20);
        screen.write([send(1, 10), send(2, 20), send(1, 30)].concat().as_bytes());
        let sent = images(&screen);
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains(&png(30, 30)[..64]) && sent[1].contains("i=2,"), "newest first, an id's last use");
    }

    #[test]
    fn animating_a_png_leaves_it_as_it_is() {
        let mut screen = Terminal::new(80, 24, 1 << 20);
        screen.write(format!("\x1b_Ga=T,f=100,i=1,c=2,r=1;{}\x1b\\", png(1, 1)).as_bytes());
        let before = images(&screen);
        screen.write(b"\x1b_Ga=f,i=1,f=32,s=1,v=1;AAAAAA==\x1b\\\x1b_Ga=c,i=1,r=1,c=1\x1b\\");
        screen.write(format!("\x1b_Ga=f,i=1,f=100;{}\x1b\\", png(1, 1)).as_bytes());
        assert_eq!(images(&screen), before);
    }
}
