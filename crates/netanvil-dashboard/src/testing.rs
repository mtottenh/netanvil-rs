//! A terminal for tests: it runs a program, types, and knows what is on the screen.

use std::collections::BTreeSet;
use std::ffi::{c_int, CStr, OsStr};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use ratatui::text::Span;

/// What a program has drawn, as far as programs of this project use the abilities of
/// a terminal.
#[derive(Debug, Clone)]
pub struct Screen {
    width: usize,
    height: usize,
    /// The normal one, with everything that has scrolled out of it.
    normal: Vec<Vec<String>>,
    /// Its rows whose line goes on in the next one.
    wrapped: BTreeSet<usize>,
    /// The one that the view uses, while it is there.
    other: Option<Vec<Vec<String>>>,
    cursor: (usize, usize),
    /// Where it was on the normal screen.
    before: (usize, usize),
    pub shows_cursor: bool,
    pub marks_pastes: bool,
    wraps: bool,
    /// Every sign takes one column, as in some terminals.
    pub is_narrow: bool,
    /// All numbers that have changed the style so far.
    pub styles: BTreeSet<u16>,
    /// What this does not know.
    pub unknown: Vec<String>,
    rest: Vec<u8>,
}

impl Screen {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            normal: vec![vec![" ".into(); width]; height],
            wrapped: BTreeSet::new(),
            other: None,
            cursor: (0, 0),
            before: (0, 0),
            shows_cursor: true,
            marks_pastes: false,
            wraps: true,
            is_narrow: false,
            styles: BTreeSet::new(),
            unknown: Vec::new(),
            rest: Vec::new(),
        }
    }

    /// Whether the view is there, and not the normal screen.
    pub fn is_other(&self) -> bool {
        self.other.is_some()
    }

    fn rows(&mut self) -> &mut [Vec<String>] {
        let height = self.height;
        let rows = self.other.as_mut().unwrap_or(&mut self.normal);
        let hidden = rows.len() - height;
        &mut rows[hidden..]
    }

    fn text_of(rows: &[Vec<String>]) -> String {
        let rows = rows.iter().map(|row| row.concat().trim_end().to_owned());
        rows.collect::<Vec<_>>().join("\n").trim_end().into()
    }

    /// What can be seen.
    pub fn text(&self) -> String {
        let rows = self.other.as_ref().unwrap_or(&self.normal);
        Self::text_of(&rows[rows.len() - self.height..])
    }

    /// Everything that was printed without the view, in lines of any length.
    pub fn normal(&self) -> String {
        let mut text = String::new();
        for (y, row) in self.normal.iter().enumerate() {
            text.push_str(&row.concat());
            if !self.wrapped.contains(&y) {
                text.truncate(text.trim_end_matches(' ').len());
                text.push('\n');
            }
        }
        text.trim_end().into()
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        for rows in [Some(&mut self.normal), self.other.as_mut()] {
            let Some(rows) = rows else { continue };
            rows.iter_mut().for_each(|r| r.resize(width, " ".into()));
            while rows.len() < height {
                rows.push(vec![" ".into(); width]);
            }
        }
        if let Some(rows) = &mut self.other {
            rows.truncate(height);
        }
        (self.width, self.height) = (width, height);
        self.cursor = (self.cursor.0.min(width - 1), self.cursor.1.min(height - 1));
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.rest.extend(bytes);
        let bytes = std::mem::take(&mut self.rest);
        let mut at = 0;
        while at < bytes.len() {
            match self.take(&bytes[at..]) {
                Some(length) => at += length,
                None => break,
            }
        }
        self.rest = bytes[at..].to_vec();
    }

    /// Returns how many bytes were used, or `None` if some are missing.
    fn take(&mut self, bytes: &[u8]) -> Option<usize> {
        match bytes[0] {
            b'\r' => self.cursor.0 = 0,
            b'\n' => self.new_line(),
            0x08 => self.cursor.0 = self.cursor.0.saturating_sub(1),
            0x07 => {}
            0x1b => return self.code(bytes),
            byte if byte < 0x20 || byte == 0x7f => self.unknown.push(format!("{byte:#x}")),
            _ => {
                let end = bytes.len().min(4);
                let text = match std::str::from_utf8(&bytes[..end]) {
                    Ok(text) => text,
                    Err(e) if e.valid_up_to() > 0 => {
                        std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
                    }
                    Err(e) if e.error_len().is_none() => return None,
                    Err(_) => {
                        self.unknown.push(format!("{:#x}", bytes[0]));
                        return Some(1);
                    }
                };
                let c = text.chars().next().unwrap();
                self.print(c);
                return Some(c.len_utf8());
            }
        }
        Some(1)
    }

    fn new_line(&mut self) {
        if self.cursor.1 + 1 < self.height {
            self.cursor.1 += 1;
        } else if self.other.is_none() {
            self.normal.push(vec![" ".into(); self.width]);
        }
    }

    fn print(&mut self, c: char) {
        let (mut x, y) = self.cursor;
        let width = Span::raw(c.to_string()).width();
        let before = &mut self.rows()[y][x.saturating_sub(1)];
        if width == 0 || before.ends_with('\u{200d}') {
            // It belongs to the sign before.
            before.push(c);
            return;
        }
        let width = if self.is_narrow { 1 } else { width };
        if x + width > self.width {
            if self.wraps {
                if self.other.is_none() {
                    self.wrapped.insert(self.normal.len() - self.height + y);
                }
                self.cursor.0 = 0;
                self.new_line();
                return self.print(c);
            }
            x = self.width - width;
        }
        let y = self.cursor.1;
        let row = &mut self.rows()[y];
        row[x] = c.to_string();
        // A wide sign takes the place of what comes after it.
        (1..width).for_each(|n| row[x + n].clear());
        self.cursor.0 = x + width;
    }

    fn code(&mut self, bytes: &[u8]) -> Option<usize> {
        if *bytes.get(1)? != b'[' {
            self.unknown.push(format!("{:?}", char::from(bytes[1])));
            return Some(2);
        }
        let is_last = |byte: &u8| (0x40..=0x7e).contains(byte);
        let end = bytes[2..].iter().position(is_last)? + 2;
        let text = String::from_utf8_lossy(&bytes[2..end]).into_owned();
        let numbers: Vec<u16> = text.split(';').filter_map(|n| n.parse().ok()).collect();
        let is_set = bytes[end] == b'h';
        match (&text[..], bytes[end]) {
            (_, b'm') => {
                self.styles.extend(&numbers);
            }
            (_, b'H') => {
                let number = |n: usize| usize::from(*numbers.get(n).unwrap_or(&1)).max(1) - 1;
                let (width, height) = (self.width, self.height);
                self.cursor = (number(1).min(width - 1), number(0).min(height - 1));
            }
            ("2", b'J') => {
                let rows = self.rows().iter_mut().flatten();
                rows.for_each(|sign| *sign = " ".into());
            }
            ("" | "0", b'K') => {
                let (x, y) = self.cursor;
                let row = self.rows()[y].iter_mut();
                row.skip(x).for_each(|sign| *sign = " ".into());
            }
            ("?1049", b'h') if self.other.is_none() => {
                self.before = self.cursor;
                self.other = Some(vec![vec![" ".into(); self.width]; self.height]);
            }
            ("?1049", b'l') if self.other.is_some() => {
                self.cursor = self.before;
                self.other = None;
            }
            ("?1049", b'h' | b'l') => {}
            ("?25", b'h' | b'l') => self.shows_cursor = is_set,
            ("?2004", b'h' | b'l') => self.marks_pastes = is_set,
            ("?7", b'h' | b'l') => self.wraps = is_set,
            (text, last) => self.unknown.push(format!("{text}{}", char::from(last))),
        }
        Some(end + 1)
    }
}

/// A program in a terminal of its own.
pub struct Terminal {
    pub screen: Screen,
    /// `None` once the terminal is gone.
    master: Option<File>,
    /// What programs open to write to it.
    name: PathBuf,
    child: Child,
    /// Nobody reads what the program writes.
    pub is_stalled: bool,
    /// How it was before the program came.
    before: String,
}

/// Nothing here takes that long, unless it never happens.
const LIMIT: Duration = Duration::from_secs(60);

fn check(result: c_int) {
    assert!(result >= 0, "{}", std::io::Error::last_os_error());
}

fn size(width: usize, height: usize) -> libc::winsize {
    libc::winsize {
        ws_col: width as u16,
        ws_row: height as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Terminal {
    /// Its input is this terminal, and so are its output and errors, unless they go
    /// to a file.
    pub fn run(
        command: &mut Command,
        (width, height): (usize, usize),
        stdout: Option<File>,
        stderr: Option<File>,
    ) -> Self {
        let (mut master, mut tty) = (-1, -1);
        let mut name = [0; 256];
        let size = size(width, height);
        // It is not changed, but not every system promises that.
        let size = std::ptr::from_ref(&size).cast_mut();
        // SAFETY: the pointers are valid or null. Both descriptors are new, so they
        // belong to nobody else.
        let (master, tty) = unsafe {
            let to = name.as_mut_ptr();
            check(libc::openpty(&mut master, &mut tty, to, null_mut(), size));
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(tty))
        };
        // SAFETY: names are much shorter, so there is a zero at the end.
        let name = unsafe { CStr::from_ptr(name.as_ptr()) };
        for (fd, command, value) in [
            (&master, libc::F_SETFD, libc::FD_CLOEXEC),
            (&tty, libc::F_SETFD, libc::FD_CLOEXEC),
            (&master, libc::F_SETFL, libc::O_NONBLOCK),
        ] {
            // SAFETY: this only changes a flag of a descriptor that is open.
            check(unsafe { libc::fcntl(fd.as_raw_fd(), command, value) });
        }
        let before = settings(&master);
        let or_tty = |file: Option<File>| match file {
            Some(file) => Stdio::from(file),
            None => Stdio::from(tty.try_clone().unwrap()),
        };
        command
            .stdin(or_tty(None))
            .stdout(or_tty(stdout))
            .stderr(or_tty(stderr));
        // SAFETY: these functions may be called after a fork. The terminal is stdin.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                match libc::ioctl(0, libc::TIOCSCTTY, 0) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        let child = command.spawn().unwrap();
        // Else there would always be somebody who has the terminal open.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Self {
            screen: Screen::new(width, height),
            master: Some(master.into()),
            name: OsStr::from_bytes(name.to_bytes()).into(),
            child,
            is_stalled: false,
            before,
        }
    }

    /// Read nothing any more, and take all room that is left in its buffer. What is
    /// on the screen is of no use afterwards.
    pub fn fill(&mut self) {
        self.is_stalled = true;
        let mut options = File::options();
        let options = options.write(true);
        let options = options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        let mut tty = options.open(&self.name).unwrap();
        // The kernel makes some room when it moves what it has.
        for _ in 0..20 {
            while tty.write(b" ").is_ok_and(|written| written > 0) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Take what the program has written until now. Returns whether there was any.
    fn read(&mut self) -> bool {
        let mut buf = [0; 65536];
        let Some(master) = self.master.as_mut().filter(|_| !self.is_stalled) else {
            return false;
        };
        // It is an error if there is nothing, or nobody who has the terminal open.
        let read = master.read(&mut buf).unwrap_or(0);
        self.screen.feed(&buf[..read]);
        read > 0
    }

    fn master(&self) -> &File {
        self.master.as_ref().expect("the terminal is still there")
    }

    /// Wait until the screen is as described.
    #[track_caller]
    pub fn wait_for(&mut self, what: &str, is_it: impl Fn(&Screen) -> bool) {
        let begin = Instant::now();
        while self.read() || !is_it(&self.screen) {
            let has_ended = self.has_ended() && !self.read();
            if has_ended && is_it(&self.screen) {
                return;
            }
            if has_ended || begin.elapsed() > LIMIT {
                let (text, normal) = (self.screen.text(), self.screen.normal());
                panic!("no {what}.\nScreen:\n{text}\nNormal screen:\n{normal}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Wait until this can be seen.
    #[track_caller]
    pub fn wait_for_text(&mut self, text: &str) {
        self.wait_for(&format!("{text:?}"), |screen| screen.text().contains(text));
    }

    pub fn send(&mut self, keys: &str) {
        self.master().write_all(keys.as_bytes()).unwrap();
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.screen.resize(width, height);
        let size = size(width, height);
        // SAFETY: the pointer is valid.
        check(unsafe { libc::ioctl(self.master().as_raw_fd(), libc::TIOCSWINSZ, &size) });
    }

    /// As when the window is closed, or the connection breaks.
    pub fn hang_up(&mut self) {
        self.master = None;
    }

    /// To the program in the foreground, also if a shell has started it.
    pub fn signal(&self, signal: c_int) {
        let group = match &self.master {
            // SAFETY: this only returns a number.
            Some(master) => unsafe { libc::tcgetpgrp(master.as_raw_fd()) },
            None => self.child.id() as i32,
        };
        assert!(group > 1, "nobody is in the foreground");
        // SAFETY: this only sends a signal, and not to everybody.
        check(unsafe { libc::kill(-group, signal) });
    }

    /// The number of the program.
    pub fn process(&self) -> i32 {
        self.child.id() as i32
    }

    pub fn has_ended(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// Wait for the end of the program and take all that it has written.
    #[track_caller]
    pub fn end(&mut self) -> ExitStatus {
        let begin = Instant::now();
        while !self.has_ended() {
            self.read();
            let text = || self.screen.text();
            assert!(begin.elapsed() < LIMIT, "it does not end:\n{}", text());
            std::thread::sleep(Duration::from_millis(5));
        }
        while self.read() {}
        self.child.wait().unwrap()
    }

    /// Whether it is as it was before the program came.
    pub fn is_restored(&self) -> bool {
        let screen = &self.screen;
        !screen.is_other()
            && screen.shows_cursor
            && !screen.marks_pastes
            && screen.wraps
            && self.has_its_settings()
    }

    /// Whether what somebody types is a line for the shell again, whatever is on the
    /// screen.
    pub fn has_its_settings(&self) -> bool {
        settings(self.master()) == self.before
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // It has ended, unless the test has failed.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a program can change about a terminal.
fn settings(terminal: &impl AsRawFd) -> String {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: the pointer is valid, and it is only read if it was written.
    let settings = unsafe {
        let result = libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr());
        check(result);
        settings.assume_init()
    };
    let libc::termios {
        c_iflag,
        c_oflag,
        c_cflag,
        c_lflag,
        c_cc,
        ..
    } = settings;
    format!("{c_iflag:x} {c_oflag:x} {c_cflag:x} {c_lflag:x} {c_cc:?}")
}
