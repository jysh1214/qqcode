mod preview;

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Parser;
use opencv::core::{Mat, Size};
use opencv::prelude::*;
use opencv::{imgcodecs, videoio};

use qqcode::checks::Checks;
use qqcode::crc::Checksum;
use qqcode::digest::{self, Digests};
use qqcode::fountain;
use qqcode::packet::Origin;
use qqcode::scan::{Found, Outline, Scanner};
use qqcode::{Kind, Outcome, Pipeline, Survey};

use preview::Preview;

/// The frame size that a camera is asked for unless another one is.
const CAMERA_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

/// Reads the file that `qqcode-show` has on show from the frames of a camera and writes it to the standard
/// output: `qqcode > file`. It ends by itself when the file is whole, and writes nothing before that.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Camera index, or in place of a camera a video file, an image or an image sequence (frame_%04d.png)
    #[arg(default_value = "0")]
    input: String,

    /// File to write instead of the standard output. A file that a web page shows is put together on
    /// disk as it arrives, under the name FILE.part until it is whole, where the standard output gets it
    /// in one piece at the end: a file that is larger than the memory needs this. A run that is stopped
    /// leaves FILE.part where it is, and the next one with the same FILE goes on with it, also if the
    /// page has been written anew with another matrix meanwhile
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// The checksums of the file that is to arrive, as `qqcode-show --html` writes them next to its
    /// page (NAME.checksums.txt). No other file is taken, and every megabyte of the file is held against
    /// its checksum: with -o as soon as it has arrived, where a packet that was misread is found and
    /// left out, and without -o when the file is whole
    #[arg(long, value_name = "FILE")]
    check: Option<PathBuf>,

    /// Frame size to ask a camera for, which gives the nearest one it has [default: 1920x1080]
    #[arg(long, value_parser = parse_size, value_name = "WIDTHxHEIGHT")]
    camera_size: Option<Size>,

    /// Frames a second to ask a camera for, which gives the nearest rate it has at its size. A page is
    /// read at about half as many frames a second as the camera takes [default: 30]
    #[arg(long, value_name = "FRAMES", value_parser = clap::value_parser!(u32).range(1..=1000))]
    camera_rate: Option<u32>,

    /// Show what the camera sees on this terminal while reading, with the codes that are found in it
    /// marked, for pointing the camera; q quits
    #[arg(long)]
    preview: bool,

    /// Directory to keep a record of the run in, for finding out afterwards why the reading got better or
    /// worse: every minute a line in DIR/watch.log that says how many frames of the camera showed the
    /// page, how many of those were read, how many tiles in a hundred were put right in them and where
    /// the corners of the matrix were, and two frames as the camera took them, as pictures of some 2 MB
    #[arg(long, value_name = "DIR")]
    watch: Option<PathBuf>,

    /// Let the camera rest after every MINUTES of taking frames. One that gets warm over the hours of a
    /// long file takes frames that are less sharp, and is read worse and worse until it has cooled down.
    /// It is switched off while it rests, and what the page shows meanwhile is missed, which the rounds
    /// of the page after the first bring back [default: no rest]
    #[arg(long, value_name = "MINUTES", value_parser = clap::value_parser!(u32).range(1..=1440))]
    rest_every: Option<u32>,

    /// How many minutes the camera rests each time, with --rest-every
    #[arg(long, default_value_t = 5, requires = "rest_every", value_name = "MINUTES", value_parser = clap::value_parser!(u32).range(1..=1440))]
    rest_for: u32,

    /// How many frames are searched for codes at a time [default: one for each processor but one]
    #[arg(long, value_name = "COUNT", value_parser = clap::value_parser!(u64).range(1..=256))]
    threads: Option<u64>,

    /// How many frames may wait to be searched. A camera never waits: what it takes while this many are
    /// waiting is dropped
    #[arg(long, default_value_t = 256, value_name = "FRAMES", value_parser = clap::value_parser!(u64).range(1..=65536))]
    buffer: u64,
}

fn parse_size(text: &str) -> Result<Size, String> {
    let parsed = text.split_once(['x', 'X']).and_then(|(width, height)| {
        let (width, height) = (
            width.trim().parse::<i32>().ok()?,
            height.trim().parse::<i32>().ok()?,
        );
        (width > 0 && height > 0).then(|| Size::new(width, height))
    });
    parsed.ok_or_else(|| format!("expected WIDTHxHEIGHT such as 1600x900, got {text:?}"))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        cli.output.is_some() || !io::stdout().is_terminal(),
        "the file goes to the standard output, which is this terminal: send it to a file (qqcode > FILE) or \
         name one with -o"
    );
    // The checksums are read before anything else: a list that is damaged is no use for a show that
    // takes hours.
    let checks = match &cli.check {
        Some(path) => {
            let list = path.display();
            let text = fs::read(path).with_context(|| format!("can't read {list}"))?;
            let checks = Checks::parse(&String::from_utf8_lossy(&text))
                .map_err(|why| anyhow!("{list} is no list of checksums: {why}"))?;
            // to be compared with what qqcode-show said when it wrote the list
            eprintln!(
                "{list}: the checksums of {}, {} in {}; the SHA-256 of this list is {}",
                checks.name,
                count(checks.origin.length as usize, "byte"),
                count(checks.sections(), "section"),
                digest::sha256(&text)
            );
            Some(checks)
        }
        None => None,
    };
    let sections = checks.as_ref().map(Checks::sections);
    let sha256 = checks.as_ref().map(|checks| checks.sha256.clone());
    let mut watch = match &cli.watch {
        Some(dir) => Some(
            Watch::open(dir, Instant::now())
                .with_context(|| format!("can't keep a record of the run in {}", dir.display()))?,
        ),
        None => None,
    };
    // a camera goes on whatever becomes of its frames, a file can wait
    let live = cli.input.parse::<i32>().is_ok();
    let rest = rest_of(&cli, live)?.map(Arc::new);
    let mut capture = open(&cli.input, cli.camera_size, cli.camera_rate)?;
    let mut log = Log {
        preview: if cli.preview { Some(Preview::open()?) } else { None },
        held: Vec::new(),
    };

    // The frames go from the camera into a buffer, are searched for codes by as many threads as there
    // are, and what is found in them is taken in here, in the order of the frames.
    let buffer = Arc::new(Buffer::new(cli.buffer as usize));
    let dropped = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let camera = {
        let (buffer, dropped, stop, rest) = (buffer.clone(), dropped.clone(), stop.clone(), rest.clone());
        thread::spawn(move || capture_frames(&mut capture, &buffer, live, &dropped, &stop, rest.as_deref()))
    };
    let threads = cli.threads.map_or_else(
        || thread::available_parallelism().map_or(1, |count| count.get().saturating_sub(1).max(1)),
        |count| count as usize,
    );
    // the frames come along with what was found in them where they are shown or kept
    let found = search(&buffer, threads, cli.preview || watch.is_some());

    // A file goes into the memory until it is whole, or with -o to its place as it arrives, where what a
    // run before this one left of it is gone on with.
    let store = cli.output.as_deref().map(Store::new);
    let mut pipeline = match &store {
        Some(store) => Pipeline::storing(&store.part, &store.sums).resuming(&store.index),
        None => Pipeline::new(),
    };
    if let Some(checks) = checks {
        pipeline = pipeline.checked(checks);
    }
    let mut done = false;
    let (mut frames, mut unread) = (0u64, 0u64);
    // the screen of qqcode-show that the last frame with one of its codes showed
    let mut screen = None;
    let mut file = None;
    let (mut frame_rate, mut frame_at) = (0.0, Instant::now());
    let (mut told_at, mut drawn_at) = (Instant::now(), None::<Instant>);
    // for the preview: how fast the file arrives, and the codes that were read last
    let (mut pace, mut steady) = (Pace::default(), Steady::default());
    // what was found in frames that came back before an earlier one
    let mut early: BTreeMap<u64, (Option<Mat>, Vec<Found>)> = BTreeMap::new();
    // whether the camera is known to rest, and the frame that it took last, which the preview shows
    // meanwhile
    let (mut resting, mut last) = (false, None::<Mat>);
    'frames: loop {
        let (number, frame, codes) = match found.recv_timeout(IDLE) {
            Ok(searched) => searched,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            // no frame for a while: a camera that rests has none
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let Some(until) = rest.as_ref().and_then(|rest| rest.until()) else {
                    continue;
                };
                let now = Instant::now();
                if !resting {
                    resting = true;
                    log.tell(format!(
                        "frame {frames}: the camera rests for {}",
                        span(until - now)
                    ));
                    if let Some(kept) = &mut watch
                        && let Err(error) = kept.line(now, After::Rest)
                    {
                        log.say(format!(
                            "frame {frames}: no more is kept in {}: {error:#}",
                            kept.dir.display()
                        ));
                        watch = None;
                    }
                }
                // the preview goes on, for the time that is left and for the key that ends the run
                let due = drawn_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
                if let (Some(preview), Some(frame)) = (&mut log.preview, &last)
                    && due
                {
                    let size = frame.size()?;
                    let facts = format!(
                        "{}x{} | frame {frames} | the camera rests for another {} | {}",
                        size.width,
                        size.height,
                        span(until.saturating_duration_since(now)),
                        progress(&pipeline)
                    );
                    let remark = log.held.last().map_or("", String::as_str);
                    preview.draw(frame, &Survey::default(), &facts, remark)?;
                    drawn_at = Some(Instant::now());
                }
                if let Some(preview) = &mut log.preview
                    && preview.quit_requested()?
                {
                    log.say(format!("frame {frames}: stopped by a key"));
                    break 'frames;
                }
                continue;
            }
        };
        if resting {
            resting = false;
            log.tell(format!("frame {number}: the camera is back"));
        }
        early.insert(number, (frame, codes.with_context(|| format!("frame {number}"))?));
        while let Some((frame, codes)) = early.remove(&(frames + 1)) {
            frames += 1;
            let files_before = pipeline.files();
            // on one line, as everything that is said of a frame
            let outcome = pipeline
                .take(codes)
                .map_err(|error| anyhow!("frame {frames}: {error:#}"))?;
            if let (Some(recut), Some(store)) = (pipeline.take_recut(), &store) {
                log.say(format!(
                    "frame {frames}: {} was begun in packets of {} and the page shows packets of {} now: of the \
                     {} that had arrived, {} are there in packets of that size",
                    store.part.display(),
                    count(recut.before, "byte"),
                    count(recut.symbol, "byte"),
                    count(recut.had as usize, "byte"),
                    recut.has
                ));
            }
            if let (Some(there), Some(store), Some(file)) = (pipeline.take_resumed(), &store, pipeline.file())
            {
                log.say(format!(
                    "frame {frames}: going on with {}, which has {there} of the {}",
                    store.part.display(),
                    count(file.length as usize, "byte")
                ));
            }
            for note in pipeline.take_notes() {
                log.say(format!("frame {frames}: {note}"));
            }
            if files_before > 0 && pipeline.files() > files_before {
                log.say(format!(
                    "frame {frames}: the codes of another file, which is the one that is read from here on"
                ));
                screen = None;
            }
            // once for a file: what it is to be kept in
            if files_before < pipeline.files()
                && store.is_none()
                && let Some(file) = pipeline.file().filter(|file| file.length > 1 << 30)
            {
                log.say(format!(
                    "frame {frames}: the file has {} bytes and is kept in memory until it is whole; with -o FILE \
                     it is put together on disk as it arrives",
                    file.length
                ));
            }
            let screen_before = screen;
            match outcome {
                Outcome::NoCode | Outcome::Other => {}
                Outcome::Unread => unread += 1,
                Outcome::Ready => {
                    screen = Some(Shown::Start);
                    if screen_before != screen {
                        log.say(format!(
                            "frame {frames}: start screen in view{}, waiting for the first code",
                            named(&pipeline)
                        ));
                    }
                }
                Outcome::Packet { new } => {
                    screen = Some(Shown::Codes);
                    // a line a second, not one for each of the frames
                    if new && told_at.elapsed() >= Duration::from_secs(1) {
                        told_at = Instant::now();
                        log.tell(format!("frame {frames}: {}", progress(&pipeline)));
                    }
                }
                Outcome::Corrupt => {
                    screen = None;
                    log.say(format!(
                        "frame {frames}: all of the file has arrived and is not what its checksums say, so \
                         something was misread: starting over with what is still on show"
                    ));
                }
                Outcome::Complete => {
                    done = true;
                    file = pipeline.take_file();
                    log.say(format!("frame {frames}: the file is whole"));
                }
            }
            // smoothed over the last few frames
            let now = Instant::now();
            let rate = 1.0 / now.duration_since(frame_at).as_secs_f64().max(1e-3);
            frame_rate = if frames == 1 {
                rate
            } else {
                0.9 * frame_rate + 0.1 * rate
            };
            frame_at = now;
            pace.take(now, pipeline.received().unwrap_or(0));
            steady.take(pipeline.last_survey(), now);
            if let Some(kept) = &mut watch
                && let Err(error) = kept.take(now, outcome, pipeline.last_survey(), frame.as_ref())
            {
                // the record of a run is not what the run is for
                log.say(format!(
                    "frame {frames}: no more is kept in {}: {error:#}",
                    kept.dir.display()
                ));
                watch = None;
            }
            // The terminal takes its time over a picture: a dozen of them a second are enough to point by.
            // The time is counted from where the picture before was done, which leaves the frames theirs
            // on a terminal that is slower than that.
            let due = drawn_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(80)) || done;
            if let (Some(preview), Some(frame)) = (&mut log.preview, &frame)
                && due
            {
                let size = frame.size()?;
                let facts = format!(
                    "{}x{} | frame {frames} | {frame_rate:.1} frames a second | {} | {} waiting | {}",
                    size.width,
                    size.height,
                    pace.say(),
                    buffer.waiting(),
                    progress(&pipeline)
                );
                let remark = log.held.last().map_or("", String::as_str);
                let survey = steady.show(pipeline.last_survey(), now);
                preview.draw(frame, survey, &facts, remark)?;
                drawn_at = Some(Instant::now());
                if preview.quit_requested()? {
                    log.say(format!("frame {frames}: stopped by a key"));
                    break 'frames;
                }
            }
            if done {
                break 'frames;
            }
            if frame.is_some() {
                last = frame;
            }
        }
    }
    // what there is of a file on disk stays there, with the list of it, for the run that goes on with it
    pipeline.save()?;
    if let Some(mut watch) = watch.take() {
        // the minute that the run ended in
        watch.line(Instant::now(), After::End)?;
    }
    // nothing more is wanted of the camera or of the frames that wait
    stop.store(true, Ordering::Relaxed);
    buffer.close();
    // an error of the camera's ends the run only below, where it is not in the way of a file that is whole
    let taken = camera
        .join()
        .map_err(|_| anyhow!("the camera's thread failed"))
        .flatten();
    // the terminal comes back before anything else is said
    log.close();

    let dropped = dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        eprintln!(
            "{dropped} frames of the camera were dropped, as {} were waiting to be searched: more --threads or \
             a larger --buffer keep them",
            cli.buffer
        );
    }
    if done {
        if let Err(error) = &taken {
            eprintln!("the camera failed after the frames that made the file: {error:#}");
        }
        let origin = pipeline.file().context("a file that is whole has a name")?;
        let (written, to, digests) = match store {
            Some(store) => {
                let to = store.path.display().to_string();
                let (written, digests) = store.finish(origin, sha256.as_deref())?;
                (written, to, digests)
            }
            None => {
                let file = file.unwrap_or_default();
                let mut out = io::stdout().lock();
                out.write_all(&file)
                    .and_then(|()| out.flush())
                    .context("can't write the file to the standard output")?;
                let digests = (digest::sha256(&file), digest::md5(&file));
                (file.len() as u64, "the standard output".to_owned(), digests)
            }
        };
        let bytes = if written == 1 {
            "1 byte".to_owned()
        } else {
            format!("{written} bytes")
        };
        eprintln!("{frames} frames read, {bytes} written to {to}");
        if let (Some(sections), Some(list)) = (sections, &cli.check) {
            let all = match sections {
                0 => "it is the file without a byte that they name".to_owned(),
                1 => "its one section has its checksum".to_owned(),
                sections => format!("each of its {sections} sections has its checksum"),
            };
            eprintln!("held against {}: {all}", list.display());
        }
        // to be compared with what qqcode-show prints, or sha256sum and md5sum where the file comes from
        eprintln!("SHA-256 {}", digests.0);
        eprintln!("MD5 {}", digests.1);
        return Ok(());
    }
    if taken? == 0 {
        bail!("no frame could be read from {}", cli.input);
    }
    eprintln!("{frames} frames read, nothing written");
    if let Some((parts, asked)) = pipeline.asked() {
        eprintln!("{}", lacking(parts, &asked));
    }
    if let Some((held, needed)) = pipeline.packets() {
        let kept = store.map_or(String::new(), |store| {
            format!(
                "; they are kept in {}, and the same command goes on with them",
                store.part.display()
            )
        });
        bail!("the file is not whole: {held} of the {needed} packets it takes have arrived{kept}");
    }
    if pipeline.file().is_some() {
        // its start screen, and no packet that is kept
        let unread = match unread {
            0 => String::new(),
            unread => format!(
                "; {} showed the page and could not be read: nearer, sharper, or a smaller --scale",
                count(unread as usize, "frame")
            ),
        };
        bail!("the file is not whole: none of its packets is at hand{unread}");
    }
    bail!("no frame showed a code of qqcode-show")
}

/// What is lacking of a file that the page shows in `parts` parts, and how the page is told: it goes on
/// with the whole file otherwise, and shows much that has arrived.
fn lacking(parts: usize, asked: &fountain::Asked) -> String {
    let lacking = match (asked.parts.len(), parts) {
        (1, 1) => "the one part of the file is not whole".to_owned(),
        (1, parts) => format!("1 of the {parts} parts of the file is not whole"),
        (some, parts) if some == parts => format!("none of the {parts} parts of the file is whole"),
        (some, parts) => format!("{some} of the {parts} parts of the file are not whole"),
    };
    format!(
        "{lacking}; the page shows what is lacking and nothing else, and more of the parts that lack \
         more, once it is told so: press p on it and type\n{asked}"
    )
}

/// Where a file is put together while it arrives: next to the place it is to have, under another name,
/// and moved there when it is whole and its checksum is right. Until then it stays under that name,
/// whatever ends the run, and the next run goes on with it.
struct Store {
    path: PathBuf,
    part: PathBuf,
    /// The sums of the packets of a web page, which are of no use once the file is whole
    sums: PathBuf,
    /// Which packets of a web page are in the two, which is what another run goes on by
    index: PathBuf,
}

impl Store {
    fn new(path: &Path) -> Self {
        let beside = |ending: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(ending);
            PathBuf::from(name)
        };
        Self {
            path: path.to_owned(),
            part: beside(".part"),
            sums: beside(".part.sums"),
            index: beside(".part.index"),
        }
    }

    /// Ends the writing of a file that is whole. It is read once more, for its checksum and its length,
    /// which have to be those of `origin`, and for its SHA-256, which has to be `sha256` if the checksums
    /// of the file are at hand. Returns how many bytes the file has, and its SHA-256 and MD5.
    fn finish(self, origin: Origin, sha256: Option<&str>) -> Result<(u64, (String, String))> {
        let part = self.part.display().to_string();
        let file = File::open(&self.part).with_context(|| format!("can't read {part}"))?;
        let (mut checksum, mut digests, mut length) = (Checksum::new(), Digests::default(), 0u64);
        let mut piece = vec![0u8; 1 << 20];
        loop {
            let read = file
                .read_at(&mut piece, length)
                .with_context(|| format!("can't read {part}"))?;
            if read == 0 {
                break;
            }
            checksum.update(&piece[..read]);
            digests.update(&piece[..read]);
            length += read as u64;
        }
        let digests = digests.finish();
        // nothing but this stands between a block that was solved wrongly and the file
        let named = length == origin.length && checksum.finish() == origin.checksum;
        let hashed = sha256.is_none_or(|sha256| sha256 == digests.0);
        if !(named && hashed) {
            // A file that is whole and wrong is not gone on with, as nothing says which of its
            // packets to read again: without its index the next run begins it anew.
            let _ = fs::remove_file(&self.index);
        }
        ensure!(
            named,
            "the file that was put together has not the length and the checksum that its frames name: it \
             is left as {part}"
        );
        ensure!(
            hashed,
            "the file that was put together has not the SHA-256 that its checksums name: it is left as \
             {part}"
        );
        fs::rename(&self.part, &self.path)
            .with_context(|| format!("can't move {part} to {}", self.path.display()))?;
        let _ = fs::remove_file(&self.sums);
        let _ = fs::remove_file(&self.index);
        Ok((origin.length, digests))
    }
}

/// The frames that wait to be searched for codes, in the order they were taken.
struct Buffer {
    room: usize,
    state: Mutex<Waiting>,
    changed: Condvar,
}

#[derive(Default)]
struct Waiting {
    frames: VecDeque<(u64, Mat)>,
    /// How many frames have been put in, which numbers them from 1
    taken: u64,
    closed: bool,
}

impl Buffer {
    fn new(room: usize) -> Self {
        Self {
            room,
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts a frame in. If there is no room for it, the frame is dropped, unless it is to `wait` for room.
    /// Whether it was put in.
    fn put(&self, frame: Mat, wait: bool) -> bool {
        let mut state = self.state();
        while wait && state.frames.len() >= self.room && !state.closed {
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        if state.closed || state.frames.len() >= self.room {
            return false;
        }
        state.taken += 1;
        let number = state.taken;
        state.frames.push_back((number, frame));
        self.changed.notify_all();
        true
    }

    /// The frame that has waited longest, with its number; `None` once the buffer is closed and empty.
    fn take(&self) -> Option<(u64, Mat)> {
        let mut state = self.state();
        loop {
            if let Some(frame) = state.frames.pop_front() {
                self.changed.notify_all();
                return Some(frame);
            }
            if state.closed {
                return None;
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn waiting(&self) -> usize {
        self.state().frames.len()
    }

    /// No more frames come: those that wait are still given out.
    fn end(&self) {
        self.state().closed = true;
        self.changed.notify_all();
    }

    /// No more frames are wanted: those that wait are dropped.
    fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        state.frames.clear();
        self.changed.notify_all();
    }
}

/// Where the frames come from. A trait, so that the taking of them can be tested without a camera.
trait Frames {
    /// The next frame, or `None` where there is none: a file has ended there, and a camera has missed a
    /// frame, which says nothing of the ones after it.
    fn next_frame(&mut self) -> Result<Option<Mat>>;

    /// Switches a camera off, which is what lets it cool down: one that is merely not asked for frames
    /// goes on taking them.
    fn rest(&mut self) -> Result<()>;

    /// Switches a camera on again after its rest, as it was before.
    fn wake(&mut self) -> Result<()>;
}

/// What a camera is asked for when it is opened, and again after every rest.
#[derive(Clone, Copy, Debug)]
struct Asked {
    camera: i32,
    size: Option<Size>,
    rate: Option<u32>,
}

/// Where the frames of a run come from: a camera, or a file in place of one.
#[derive(Debug)]
struct Source {
    capture: videoio::VideoCapture,
    /// What a camera was asked for, which a file was not
    asked: Option<Asked>,
}

/// How many times more a camera is asked to come back after a rest if it does not at once, and how long
/// it is left alone after each of them.
const WAKE_TRIES: u32 = 10;
const WAKE_PAUSE: Duration = Duration::from_secs(1);

impl Frames for Source {
    fn next_frame(&mut self) -> Result<Option<Mat>> {
        let mut frame = Mat::default();
        Ok((self.capture.read(&mut frame)? && !frame.empty()).then_some(frame))
    }

    fn rest(&mut self) -> Result<()> {
        Ok(self.capture.release()?)
    }

    fn wake(&mut self) -> Result<()> {
        let asked = self.asked.context("a file has no camera to switch on")?;
        let mut tries = 0;
        loop {
            match camera(asked) {
                Ok((capture, _)) => {
                    self.capture = capture;
                    return Ok(());
                }
                // what has arrived of a file over hours is not given up for a camera that takes a moment
                Err(_) if tries < WAKE_TRIES => {
                    tries += 1;
                    thread::sleep(WAKE_PAUSE);
                }
                Err(error) => return Err(error.context("the camera did not come back after its rest")),
            }
        }
    }
}

/// How long the taking in of the frames waits for one before it looks at what else there is to do.
const IDLE: Duration = Duration::from_millis(200);

/// How long a camera that rests sleeps before it looks whether the run has been stopped.
const REST_STEP: Duration = Duration::from_millis(100);

/// When a camera rests: for `lasts`, each time it has taken frames for `every`.
struct Rest {
    every: Duration,
    lasts: Duration,
    /// Until when the camera rests, while it does: whoever waits for its frames goes by this
    until: Mutex<Option<Instant>>,
}

impl Rest {
    fn new(every: Duration, lasts: Duration) -> Self {
        Self {
            every,
            lasts,
            until: Mutex::default(),
        }
    }

    /// Until when the camera rests, or `None` while it takes frames.
    fn until(&self) -> Option<Instant> {
        *self.until.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, until: Option<Instant>) {
        *self.until.lock().unwrap_or_else(PoisonError::into_inner) = until;
    }
}

/// When the camera is to rest, going by the options: never unless `--rest-every` says so, which is for a
/// camera and not for a file.
fn rest_of(cli: &Cli, live: bool) -> Result<Option<Rest>> {
    let Some(every) = cli.rest_every else {
        return Ok(None);
    };
    ensure!(live, "--rest-every is for a camera, which {} is not", cli.input);
    let minutes = |minutes: u32| Duration::from_secs(60 * u64::from(minutes));
    Ok(Some(Rest::new(minutes(every), minutes(cli.rest_for))))
}

/// `5 minutes`, `4 min 12 s`, `48 s`.
fn span(time: Duration) -> String {
    let seconds = time.as_secs_f64().round() as u64;
    match (seconds / 60, seconds % 60) {
        (0, seconds) => format!("{seconds} s"),
        (minutes, 0) => count(minutes as usize, "minute"),
        (minutes, seconds) => format!("{minutes} min {seconds} s"),
    }
}

/// How many times in a row a camera may have no frame before it is taken to have none any more, and how
/// long it is left alone after each of them.
const CAMERA_MISSES: u32 = 5;
const CAMERA_PAUSE: Duration = Duration::from_millis(100);

/// Ends a buffer when it is dropped: however the taking of the frames ends, with an error as well, the
/// threads that wait for more of them are told that none come.
struct Ending<'a>(&'a Buffer);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Puts the frames of a camera or file into the buffer until they end or `stop` says so, and ends the
/// buffer. Returns how many frames there were.
///
/// A file ends where it has no frame. A camera that has none has missed one, or one came through the cable
/// damaged, and is asked for the next: only [`CAMERA_MISSES`] of them in a row are the end of it, and what
/// has arrived of a file is not lost to one of them.
///
/// A camera that is to `rest` is switched off each time it has taken frames for as long as that says, and
/// on again when it has rested, unless the run is stopped meanwhile.
fn capture_frames(
    source: &mut impl Frames,
    buffer: &Buffer,
    live: bool,
    dropped: &AtomicU64,
    stop: &AtomicBool,
    rest: Option<&Rest>,
) -> Result<u64> {
    let _ending = Ending(buffer);
    let (mut taken, mut missed) = (0, 0);
    let mut awake = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if let Some(rest) = rest
            && awake.elapsed() >= rest.every
        {
            source.rest()?;
            let until = Instant::now() + rest.lasts;
            rest.set(Some(until));
            while !stop.load(Ordering::Relaxed) {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                thread::sleep(left.min(REST_STEP));
            }
            if stop.load(Ordering::Relaxed) {
                rest.set(None);
                break;
            }
            let woken = source.wake();
            rest.set(None);
            woken?;
            (awake, missed) = (Instant::now(), 0);
        }
        let Some(frame) = source.next_frame()? else {
            missed += 1;
            if !live || missed == CAMERA_MISSES {
                break;
            }
            thread::sleep(CAMERA_PAUSE);
            continue;
        };
        missed = 0;
        taken += 1;
        if !buffer.put(frame, !live) && !stop.load(Ordering::Relaxed) {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok(taken)
}

/// What the threads that search the frames hand on: the number of a frame, the frame itself where it is to
/// be shown, and what was found in it.
type Searched = (u64, Option<Mat>, Result<Vec<Found>>);

/// Starts as many threads as `threads` says, which search the frames of the buffer for codes, and returns
/// where what they found arrives, in no order. A frame comes with it only if it is `shown`, as the preview
/// does: it is of no other use once it is searched.
///
/// No more of them wait there than there are threads. Where the frames are taken in more slowly than they
/// are searched, the threads wait, the buffer fills, and a camera drops what it takes then, as `--buffer`
/// says: the frames are kept in the buffer and do not pile up behind it.
fn search(buffer: &Arc<Buffer>, threads: usize, shown: bool) -> mpsc::Receiver<Searched> {
    let scanner = Arc::new(Scanner::default());
    let (found_by, found) = mpsc::sync_channel(threads);
    for _ in 0..threads {
        let (buffer, scanner, found_by) = (buffer.clone(), scanner.clone(), found_by.clone());
        thread::spawn(move || {
            while let Some((number, frame)) = buffer.take() {
                let codes = scanner.scan(&frame);
                if found_by.send((number, shown.then_some(frame), codes)).is_err() {
                    break;
                }
            }
        });
    }
    found
}

/// The screens of `qqcode-show`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Start,
    Codes,
}

/// `1 byte`, `2 bytes`.
fn count(number: usize, of: &str) -> String {
    match number {
        1 => format!("1 {of}"),
        number => format!("{number} {of}s"),
    }
}

/// `: notes.txt, 12345 bytes`, as far as the start screen said so.
fn named(pipeline: &Pipeline) -> String {
    let Some(file) = pipeline.file() else {
        return String::new();
    };
    let size = count(file.length as usize, "byte");
    match pipeline.name() {
        Some(name) => format!(": {name}, {size}"),
        None => format!(": {size}"),
    }
}

/// `16.5 %`: how much of a whole a part of it is, in parts of a hundred and tenths of one. It is not
/// rounded up, so that a file is at 100 when all of it has arrived and not before; a file without a byte
/// is whole.
fn share(part: u64, whole: u64) -> String {
    let tenths = if whole == 0 {
        1000
    } else {
        part as u128 * 1000 / whole as u128
    };
    format!("{}.{} %", tenths / 10, tenths % 10)
}

/// `2048 of 12345 bytes (16.5 %)`: how much of the file on show has arrived.
fn progress(pipeline: &Pipeline) -> String {
    match (pipeline.received(), pipeline.file()) {
        (Some(received), Some(file)) => {
            let bytes = format!(
                "{received} of {} ({})",
                count(file.length as usize, "byte"),
                share(received, file.length)
            );
            let packets = match pipeline.packets() {
                Some((held, needed)) => format!("{bytes}, {held} of {needed} packets"),
                None => bytes,
            };
            match pipeline.sound() {
                Some((sound, sections)) => format!("{packets}, {sound} of {sections} sections checked"),
                None => packets,
            }
        }
        _ => "no code of qqcode-show read".to_owned(),
    }
}

/// The time that [`Pace`] goes by.
const PACE_OVER: Duration = Duration::from_secs(5);

/// How fast the file arrives: what came of it in the last seconds, over that time. This is what tells
/// whether another `--scale`, another `--rate` or another place for the camera is for the better: it
/// counts the frames of the page that are read, each once, and none of those that are not.
#[derive(Default)]
struct Pace {
    /// How much of the file had arrived at a time, from the last time that is [`PACE_OVER`] ago on
    marks: VecDeque<(Instant, u64)>,
}

impl Pace {
    fn take(&mut self, at: Instant, received: u64) {
        // another file, or this one begun anew: what came before is not of it
        if self.marks.back().is_some_and(|(_, before)| received < *before) {
            self.marks.clear();
        }
        self.marks.push_back((at, received));
        while self.marks.len() > 1 && at.duration_since(self.marks[1].0) >= PACE_OVER {
            self.marks.pop_front();
        }
    }

    /// Bytes a second.
    fn rate(&self) -> f64 {
        let (Some((from, before)), Some((to, now))) = (self.marks.front(), self.marks.back()) else {
            return 0.0;
        };
        let time = to.duration_since(*from).as_secs_f64();
        if time > 0.0 {
            (now - before) as f64 / time
        } else {
            0.0
        }
    }

    /// `27.4 kB a second`
    fn say(&self) -> String {
        format!("{:.1} kB a second", self.rate() / 1000.0)
    }
}

/// How long the preview goes on showing the codes of a frame in which one was read while none is read in
/// the frames after it.
const HOLD: Duration = Duration::from_millis(500);

/// What the preview shows of the codes in view: those of the frame at hand, or those of the last frame
/// in which one was read, if that is less than [`HOLD`] ago and none is read in this one.
///
/// A camera takes a frame in every few while the page changes, which is read as none and costs nothing,
/// as the frame before or after it has the same packet. Shown for what it is, every time, that looks like
/// a page that can't be read, and has whoever points the camera try to mend what is not broken.
#[derive(Default)]
struct Steady {
    read: Option<(Instant, Survey)>,
}

impl Steady {
    fn reads(survey: &Survey) -> bool {
        survey.leading().is_some_and(|code| code.kind != Kind::Unread)
    }

    fn take(&mut self, survey: &Survey, at: Instant) {
        if Self::reads(survey) {
            self.read = Some((at, survey.clone()));
        }
    }

    fn show<'a>(&'a self, survey: &'a Survey, at: Instant) -> &'a Survey {
        match &self.read {
            Some((then, read)) if !Self::reads(survey) && at.duration_since(*then) < HOLD => read,
            _ => survey,
        }
    }
}

/// How long the reading goes on between two lines of [`Watch`].
const WATCH_EVERY: Duration = Duration::from_secs(60);

/// How many frames in a row are kept as pictures after each line. A camera that takes two frames to one of
/// the page takes every other one while the page changes: of two in a row, one shows the page at rest.
const WATCH_PICTURES: u32 = 2;

/// What a stretch of the run was like.
#[derive(Default)]
struct Stretch {
    frames: u64,
    /// The frames in which the matrix was made out, and those of them in which it was read
    sighted: u64,
    read: u64,
    /// The packets that told something new
    new: u64,
    /// The shares of the tiles that were put right in the frames that were read, summed up, and the
    /// largest of them
    wrong: f64,
    worst: f32,
    /// The pixels to a tile, summed up over the frames in which the matrix was read, and over those in
    /// which it was not: of a matrix that is not read, they are a guess from its finder patterns
    size: f64,
    guessed: f64,
    /// Where the matrix was in the last frame in which it was read, or in which it was made out if it
    /// was read in none, and which of the two it is
    outline: Option<(bool, Outline)>,
}

impl Stretch {
    fn take(&mut self, outcome: Outcome, survey: &Survey) {
        self.frames += 1;
        self.new += u64::from(outcome == Outcome::Packet { new: true });
        let Some(code) = survey.leading() else {
            return;
        };
        self.sighted += 1;
        let read = code.kind != Kind::Unread;
        if read {
            self.read += 1;
            self.size += f64::from(code.module_size);
            self.wrong += f64::from(code.wrong);
            self.worst = self.worst.max(code.wrong);
        } else {
            self.guessed += f64::from(code.module_size);
        }
        // the corners of a matrix that is read are in its own order, which those of one that is not
        // need not be
        if read || !self.outline.is_some_and(|(read, _)| read) {
            self.outline = Some((read, code.outline));
        }
    }

    /// `1800 frames, 1794 with the page, 902 read, 897 new | 9.4 % put right, 13.1 % at most | 8.7 px a tile
    /// | corners (33,235) (1210,188) (1244,852) (35,873)`
    fn say(&self) -> String {
        let mut parts = vec![format!(
            "{}, {} with the page, {} read, {} new",
            count(self.frames as usize, "frame"),
            self.sighted,
            self.read,
            self.new
        )];
        if self.read > 0 {
            parts.push(format!(
                "{:.1} % put right, {:.1} % at most",
                100.0 * self.wrong / self.read as f64,
                100.0 * self.worst
            ));
        }
        if let Some((_, outline)) = self.outline {
            let size = match self.read {
                0 => self.guessed / self.sighted as f64,
                read => self.size / read as f64,
            };
            parts.push(format!("{size:.1} px a tile"));
            let corners = outline.map(|corner| format!("({:.0},{:.0})", corner.x, corner.y));
            parts.push(format!("corners {}", corners.join(" ")));
        }
        parts.join(" | ")
    }
}

/// The date and the time of day, in UTC, at a number of seconds after 1970 began: `2026-11-29` and
/// `14:45:08`.
fn clock(seconds: u64) -> (String, String) {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // counted in years that begin with March, of which the day that a leap year adds is the last, and in
    // the 400 years after which the calendar comes round
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (month, year) = if month < 10 {
        (month + 3, 400 * era + year)
    } else {
        (month - 9, 400 * era + year + 1)
    };
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{:02}:{:02}:{:02}", rest / 3600, rest / 60 % 60, rest % 60),
    )
}

/// What comes after a line of [`Watch`]: the frames that are kept as pictures, a rest of the camera, or
/// nothing more of the run.
#[derive(Clone, Copy)]
enum After {
    Pictures,
    Rest,
    End,
}

/// What `--watch` keeps of a run, for finding out afterwards why the reading got better or worse over the
/// hours: a line every minute that says how the minute went, and frames of the camera as pictures, which
/// show what the lines can't: whether the page got darker or less sharp, or moved.
struct Watch {
    dir: PathBuf,
    lines: File,
    /// When the stretch at hand began, and what there was in it
    since: Instant,
    stretch: Stretch,
    /// How many of the frames that follow are still to be kept as pictures, and the name they go by
    pictures: u32,
    name: String,
}

impl Watch {
    /// Begins or goes on with the record in `dir`, which is made if it is not there. The lines of a run
    /// follow those of the runs before it.
    fn open(dir: &Path, now: Instant) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let lines = File::options()
            .create(true)
            .append(true)
            .open(dir.join("watch.log"))?;
        Ok(Self {
            dir: dir.to_owned(),
            lines,
            since: now,
            stretch: Stretch::default(),
            pictures: 0,
            name: String::new(),
        })
    }

    /// Takes what became of a frame, and the frame itself, which is kept if it follows a line.
    fn take(&mut self, now: Instant, outcome: Outcome, survey: &Survey, frame: Option<&Mat>) -> Result<()> {
        if let Some(frame) = frame
            && self.pictures > 0
        {
            let number = WATCH_PICTURES - self.pictures + 1;
            self.pictures -= 1;
            let path = self.dir.join(format!("{}-{number}.png", self.name));
            let written = imgcodecs::imwrite_def(&path, frame)?;
            ensure!(written, "can't write {}", path.display());
        }
        // a stretch begins with its first frame: the time before it is not of it, which a camera may have
        // rested for
        if self.stretch.frames == 0 {
            self.since = now;
        }
        self.stretch.take(outcome, survey);
        if now.duration_since(self.since) >= WATCH_EVERY {
            self.line(now, After::Pictures)?;
        }
        Ok(())
    }

    /// Writes the line of the stretch at hand, if there was a frame in it, with what comes `after` it, and
    /// begins the next stretch.
    fn line(&mut self, now: Instant, after: After) -> Result<()> {
        let stretch = std::mem::take(&mut self.stretch);
        self.since = now;
        if stretch.frames == 0 {
            return Ok(());
        }
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let (date, time) = clock(seconds);
        let after = match after {
            After::Pictures => {
                self.name = format!("{}-{}", date.replace('-', ""), time.replace(':', ""));
                self.pictures = WATCH_PICTURES;
                let names = (1..=WATCH_PICTURES).map(|number| format!("{}-{number}.png", self.name));
                format!("the frames after it: {}", names.collect::<Vec<_>>().join(", "))
            }
            After::Rest => "the camera rests".to_owned(),
            After::End => "the run ends".to_owned(),
        };
        writeln!(self.lines, "{date} {time} UTC | {} | {after}", stretch.say())?;
        Ok(())
    }
}

/// Where the remarks about the run go: to stderr, at once or, while the preview has the terminal, when it
/// has given it back.
struct Log {
    preview: Option<Preview>,
    /// The remarks made while the preview was on
    held: Vec<String>,
}

impl Log {
    fn say(&mut self, remark: impl Into<String>) {
        let remark = remark.into();
        if self.preview.is_some() {
            self.held.push(remark);
        } else {
            eprintln!("{remark}");
        }
    }

    /// Says what the preview shows as it happens, and what is of no interest afterwards: nothing while
    /// the preview is on.
    fn tell(&mut self, remark: impl Into<String>) {
        if self.preview.is_none() {
            eprintln!("{}", remark.into());
        }
    }

    /// Ends the preview, if there is one, and prints what was said meanwhile: by the libraries, which
    /// the preview kept off the terminal, and here.
    fn close(&mut self) {
        if let Some(preview) = self.preview.take() {
            for line in preview.close() {
                eprintln!("{line}");
            }
        }
        for remark in self.held.drain(..) {
            eprintln!("{remark}");
        }
    }
}

impl Drop for Log {
    /// Also when an error ends the run, the terminal comes back before anything is printed.
    fn drop(&mut self) {
        self.close();
    }
}

/// Opens a camera for a plain number, a file or image sequence for anything else. A camera is asked for
/// frames of `camera_size`, or of [`CAMERA_SIZE`], and for `camera_rate` of them a second, or for
/// [`CAMERA_RATE`], and says on stderr what frames it gives.
fn open(input: &str, camera_size: Option<Size>, camera_rate: Option<u32>) -> Result<Source> {
    let Ok(number) = input.parse::<i32>() else {
        ensure!(
            camera_size.is_none(),
            "--camera-size is for a camera, which {input} is not"
        );
        ensure!(
            camera_rate.is_none(),
            "--camera-rate is for a camera, which {input} is not"
        );
        let capture = videoio::VideoCapture::from_file(input, videoio::CAP_ANY)?;
        ensure!(capture.is_opened()?, "can't open {input}");
        return Ok(Source { capture, asked: None });
    };
    let asked = Asked {
        camera: number,
        size: camera_size,
        rate: camera_rate,
    };
    let (capture, size) = camera(asked)?;
    let camera = number;
    let rate = capture.property(videoio::CAP_PROP_FPS)?;
    let pace = if rate > 0.0 {
        format!(", {rate:.0} a second")
    } else {
        String::new()
    };
    eprintln!("camera {camera}: {}x{} frames{pace}", size.width, size.height);
    if let Some(wanted) = camera_size.filter(|wanted| *wanted != size) {
        eprintln!(
            "  it has no {}x{} frames, this is the nearest size (`v4l2-ctl --list-formats-ext` lists them)",
            wanted.width, wanted.height
        );
    }
    if let Some(note) = camera_rate.and_then(|wanted| other_rate(wanted, rate)) {
        eprintln!("{note}");
    }
    Ok(Source {
        capture,
        asked: Some(asked),
    })
}

/// Opens a camera and asks it for what it is `asked` for: frames of that size, or of [`CAMERA_SIZE`], and
/// that many of them a second, or [`CAMERA_RATE`]. Returns it with the size of the frames it gives.
fn camera(asked: Asked) -> Result<(videoio::VideoCapture, Size)> {
    let mut capture = videoio::VideoCapture::new(asked.camera, videoio::CAP_ANY)?;
    ensure!(capture.is_opened()?, "can't open camera {}", asked.camera);
    let size = request_size(
        &mut capture,
        asked.size.unwrap_or(CAMERA_SIZE),
        asked.rate.map_or(CAMERA_RATE, f64::from),
    )?;
    Ok((capture, size))
}

/// What is to be said of a camera that was asked for `wanted` frames a second and gives `given`, if those
/// are not the same. A camera that does not say what it gives is said nothing of.
fn other_rate(wanted: u32, given: f64) -> Option<String> {
    (given > 0.0 && given.round() != wanted as f64).then(|| {
        format!(
            "  it has no {wanted} frames a second of this size, this is the nearest rate (`v4l2-ctl \
             --list-formats-ext` lists them)"
        )
    })
}

/// What is asked of a camera apart from frames. A trait, so that the asking can be tested without a camera.
trait Camera {
    fn property(&self, id: i32) -> Result<f64>;
    /// Whether the camera took the value
    fn set_property(&mut self, id: i32, value: f64) -> Result<bool>;
}

impl Camera for videoio::VideoCapture {
    fn property(&self, id: i32) -> Result<f64> {
        Ok(self.get(id)?)
    }

    fn set_property(&mut self, id: i32, value: f64) -> Result<bool> {
        Ok(self.set(id, value)?)
    }
}

/// The size of the frames a camera delivers.
fn frame_size(camera: &impl Camera) -> Result<Size> {
    let pixels = |id| Ok::<_, anyhow::Error>(camera.property(id)?.round() as i32);
    Ok(Size::new(
        pixels(videoio::CAP_PROP_FRAME_WIDTH)?,
        pixels(videoio::CAP_PROP_FRAME_HEIGHT)?,
    ))
}

/// Motion JPEG as OpenCV and V4L2 name pixel formats, by the four characters `MJPG`.
const MOTION_JPEG: f64 = u32::from_le_bytes(*b"MJPG") as f64;

/// Frames a second that a camera is asked for unless `--camera-rate` says otherwise, of which it gives as
/// many as it has: what OpenCV asks for when it opens one.
const CAMERA_RATE: f64 = 30.0;

/// Asks a camera for frames of `wanted` size, `rate` of them a second. Returns the size it delivers from
/// then on, which is the nearest it has if it doesn't have that one, as the rate is the nearest it has.
///
/// A camera has each of its sizes in certain pixel formats only, and at a frame rate of its own in each.
/// USB cameras tend to have their large sizes as Motion JPEG alone, or uncompressed at a few frames a
/// second, because uncompressed frames of that size don't fit through the cable any faster. OpenCV asks in
/// the uncompressed format it prefers, so the question is repeated for Motion JPEG, and that is taken
/// where it comes nearer to the size, or as near and brings more frames a second: a page that shows fifteen
/// frames a second is not read at five, and it is read from a compressed frame as well as from any other.
///
/// The frame rate is asked for anew with every size. OpenCV does not: whenever the size or the format
/// changes, it asks the camera for the rate that the camera had before, so that one which has been at a
/// size that it has few frames a second of stays that slow at a size that it has thirty of.
fn request_size(camera: &mut impl Camera, wanted: Size, rate: f64) -> Result<Size> {
    fn ask(camera: &mut impl Camera, wanted: Size, rate: f64) -> Result<Size> {
        // the camera changes its size when the second of the two arrives
        camera.set_property(videoio::CAP_PROP_FRAME_WIDTH, wanted.width as f64)?;
        camera.set_property(videoio::CAP_PROP_FRAME_HEIGHT, wanted.height as f64)?;
        // a camera that does not take a rate keeps the one it has
        camera.set_property(videoio::CAP_PROP_FPS, rate)?;
        frame_size(camera)
    }

    let given = ask(camera, wanted, rate)?;
    let format = camera.property(videoio::CAP_PROP_FOURCC)?;
    if format == MOTION_JPEG {
        return Ok(given);
    }
    let uncompressed = camera.property(videoio::CAP_PROP_FPS)?;
    if !camera.set_property(videoio::CAP_PROP_FOURCC, MOTION_JPEG)? {
        return Ok(given);
    }
    let compressed = ask(camera, wanted, rate)?;
    // how far a size is from the one that is wanted, in width and height together
    let off = |size: Size| (size.width - wanted.width).abs() + (size.height - wanted.height).abs();
    let nearer = off(compressed) < off(given);
    let faster = off(compressed) == off(given) && camera.property(videoio::CAP_PROP_FPS)? > uncompressed;
    if nearer || faster {
        return Ok(compressed);
    }
    // no better for it: back to what the camera gave first
    camera.set_property(videoio::CAP_PROP_FOURCC, format)?;
    ask(camera, wanted, rate)
}

#[cfg(test)]
mod tests {
    use opencv::core::{CV_8UC1, CV_8UC3, Scalar};

    use super::*;

    const WIDTH: i32 = videoio::CAP_PROP_FRAME_WIDTH;
    const HEIGHT: i32 = videoio::CAP_PROP_FRAME_HEIGHT;
    const FORMAT: i32 = videoio::CAP_PROP_FOURCC;
    const RATE: i32 = videoio::CAP_PROP_FPS;
    const YUYV: f64 = u32::from_le_bytes(*b"YUYV") as f64;

    /// A size that a camera has in a pixel format: width, height, and the most frames a second it has of it.
    type Mode = (i32, i32, f64);

    /// A camera that has some sizes in each of its pixel formats and settles on the nearest one to what it
    /// is asked for, the way a V4L2 camera behaves behind OpenCV. So does its frame rate: OpenCV begins by
    /// asking for thirty frames a second, and with every other size or format asks for as many as the
    /// camera had until then, of which the camera gives no more than it has.
    struct Fake {
        formats: Vec<(f64, Vec<Mode>)>,
        format: f64,
        mode: Mode,
        /// Width and height asked for and not yet in effect, 0 if not asked for
        asked: (i32, i32),
        /// Frames a second that the camera gives
        rate: f64,
    }

    impl Fake {
        /// Starts like OpenCV does: in the first format, at the size nearest to 640x480.
        fn new(formats: &[(f64, &[Mode])]) -> Self {
            let mut fake = Self {
                formats: formats
                    .iter()
                    .map(|(format, modes)| (*format, modes.to_vec()))
                    .collect(),
                format: formats[0].0,
                mode: (0, 0, 0.0),
                asked: (0, 0),
                rate: 30.0,
            };
            fake.settle((640, 480));
            fake
        }

        fn settle(&mut self, wanted: (i32, i32)) {
            let modes = &self
                .formats
                .iter()
                .find(|(format, _)| *format == self.format)
                .unwrap()
                .1;
            let off = |mode: &&Mode| (mode.0 - wanted.0).abs() + (mode.1 - wanted.1).abs();
            self.mode = *modes.iter().min_by_key(off).unwrap();
            self.rate = self.rate.min(self.mode.2);
        }
    }

    impl Camera for Fake {
        fn property(&self, id: i32) -> Result<f64> {
            Ok(match id {
                WIDTH => self.mode.0 as f64,
                HEIGHT => self.mode.1 as f64,
                FORMAT => self.format,
                RATE => self.rate,
                _ => 0.0,
            })
        }

        fn set_property(&mut self, id: i32, value: f64) -> Result<bool> {
            match id {
                WIDTH => self.asked.0 = value as i32,
                HEIGHT => self.asked.1 = value as i32,
                FORMAT => {
                    if !self.formats.iter().any(|(format, _)| *format == value) {
                        return Ok(false);
                    }
                    self.format = value;
                    self.settle((self.mode.0, self.mode.1));
                }
                RATE => self.rate = value.min(self.mode.2),
                _ => return Ok(false),
            }
            if self.asked.0 > 0 && self.asked.1 > 0 {
                self.settle(self.asked);
                self.asked = (0, 0);
            }
            Ok(true)
        }
    }

    /// Uncompressed up to 1920x1080, of which it gets five frames a second through the cable, and Motion
    /// JPEG at thirty of any size: a common webcam.
    fn webcam() -> Fake {
        Fake::new(&[
            (YUYV, &[(640, 480, 30.0), (1280, 720, 10.0), (1920, 1080, 5.0)]),
            (
                MOTION_JPEG,
                &[(640, 480, 30.0), (1280, 720, 30.0), (1920, 1080, 30.0)],
            ),
        ])
    }

    #[test]
    fn what_is_lacking_is_said_with_what_the_page_is_to_be_told() {
        let asked = |parts: &[(usize, usize)]| fountain::Asked {
            parts: parts.to_vec(),
        };
        let told = "; the page shows what is lacking and nothing else, and more of the parts that lack more, \
                    once it is told so: press p on it and type\n";
        assert_eq!(
            lacking(73, &asked(&[(3, 2), (4, 5), (17, 1), (19, 1)])),
            format!("4 of the 73 parts of the file are not whole{told}4x2 5x5 18 20")
        );
        assert_eq!(
            lacking(73, &asked(&[(71, 1)])),
            format!("1 of the 73 parts of the file is not whole{told}72")
        );
        assert_eq!(
            lacking(2, &asked(&[(0, 9), (1, 9)])),
            format!("none of the 2 parts of the file is whole{told}1-2x9")
        );
        assert_eq!(
            lacking(1, &asked(&[(0, 1)])),
            format!("the one part of the file is not whole{told}1")
        );
    }

    #[test]
    fn camera_starts_small() -> Result<()> {
        assert_eq!(frame_size(&webcam())?, Size::new(640, 480));
        Ok(())
    }

    #[test]
    fn size_that_is_faster_compressed_switches_to_motion_jpeg() -> Result<()> {
        let mut camera = webcam();
        assert_eq!(request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?, CAMERA_SIZE);
        assert_eq!((camera.format, camera.rate), (MOTION_JPEG, 30.0));
        Ok(())
    }

    #[test]
    fn rate_is_that_of_the_size_the_camera_ends_up_with() -> Result<()> {
        // A webcam with frames of four by three: uncompressed it has seven and a half of its largest a
        // second, as Motion JPEG thirty. It was slowed down on the way there, and is not left slow.
        let mut camera = Fake::new(&[
            (YUYV, &[(640, 480, 30.0), (1280, 960, 7.5)]),
            (MOTION_JPEG, &[(640, 480, 30.0), (1280, 960, 30.0)]),
        ]);
        assert_eq!(
            request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?,
            Size::new(1280, 960)
        );
        assert_eq!((camera.format, camera.rate), (MOTION_JPEG, 30.0));
        // nor at a smaller size that it is asked for after a large one
        camera.set_property(FORMAT, YUYV)?;
        assert_eq!(
            request_size(&mut camera, Size::new(1280, 960), CAMERA_RATE)?,
            Size::new(1280, 960)
        );
        assert_eq!(
            request_size(&mut camera, Size::new(640, 480), CAMERA_RATE)?,
            Size::new(640, 480)
        );
        assert_eq!(camera.rate, 30.0);
        // a camera that has no more of a size gives what it has
        let mut slow = Fake::new(&[(MOTION_JPEG, &[(640, 480, 30.0), (1920, 1080, 15.0)])]);
        assert_eq!(request_size(&mut slow, CAMERA_SIZE, CAMERA_RATE)?, CAMERA_SIZE);
        assert_eq!(slow.rate, 15.0);
        Ok(())
    }

    #[test]
    fn size_that_is_as_fast_uncompressed_stays_uncompressed() -> Result<()> {
        let mut camera = webcam();
        assert_eq!(
            request_size(&mut camera, Size::new(640, 480), CAMERA_RATE)?,
            Size::new(640, 480)
        );
        assert_eq!(camera.format, YUYV);
        Ok(())
    }

    #[test]
    fn size_the_camera_only_has_compressed_switches_to_motion_jpeg() -> Result<()> {
        let mut camera = Fake::new(&[
            (YUYV, &[(640, 480, 30.0), (1280, 720, 10.0)]),
            (MOTION_JPEG, &[(640, 480, 30.0), (1920, 1080, 30.0)]),
        ]);
        assert_eq!(request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?, CAMERA_SIZE);
        assert_eq!(camera.format, MOTION_JPEG);
        Ok(())
    }

    #[test]
    fn size_the_camera_does_not_have_gives_the_nearest_one() -> Result<()> {
        let mut camera = Fake::new(&[
            (YUYV, &[(640, 480, 30.0), (1280, 720, 30.0)]),
            (MOTION_JPEG, &[(640, 480, 30.0), (1280, 720, 30.0)]),
        ]);
        assert_eq!(
            request_size(&mut camera, Size::new(1400, 800), CAMERA_RATE)?,
            Size::new(1280, 720)
        );
        assert_eq!(camera.format, YUYV);
        Ok(())
    }

    #[test]
    fn size_the_camera_has_in_neither_format_is_the_nearer_of_the_two() -> Result<()> {
        // Motion JPEG comes nearer to the size that is wanted, and has it not
        let mut camera = Fake::new(&[
            (YUYV, &[(640, 480, 30.0)]),
            (MOTION_JPEG, &[(640, 480, 30.0), (1280, 720, 30.0)]),
        ]);
        assert_eq!(
            request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?,
            Size::new(1280, 720)
        );
        assert_eq!(camera.format, MOTION_JPEG);
        // and where the uncompressed format does, the camera is left with that
        let mut camera = Fake::new(&[
            (YUYV, &[(640, 480, 30.0), (1280, 720, 10.0)]),
            (MOTION_JPEG, &[(640, 480, 30.0)]),
        ]);
        assert_eq!(
            request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?,
            Size::new(1280, 720)
        );
        assert_eq!((camera.format, camera.rate), (YUYV, 10.0));
        Ok(())
    }

    #[test]
    fn frames_that_are_searched_wait_to_be_taken_in() -> Result<()> {
        let blank = || Mat::new_rows_cols_with_default(48, 64, CV_8UC3, Scalar::all(240.0));
        let (threads, frames) = (2, 20);
        let buffer = Arc::new(Buffer::new(frames));
        for _ in 0..frames {
            assert!(buffer.put(blank()?, false));
        }
        buffer.end();
        let found = search(&buffer, threads, false);
        // Nothing is taken in: each thread has a frame that it can't hand on, behind as many that wait
        // for it, and the others stay in the buffer.
        let left = frames - 2 * threads;
        let patience = Instant::now() + Duration::from_secs(10);
        while buffer.waiting() != left && Instant::now() < patience {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(buffer.waiting(), left);
        // they go on as the frames are taken in, which come without the frame where it is not shown
        let mut numbers = Vec::new();
        for (number, frame, codes) in found {
            assert!(frame.is_none() && codes?.is_empty(), "frame {number}");
            numbers.push(number);
        }
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=frames as u64).collect::<Vec<_>>());

        // a frame that is shown comes with what was found in it
        let buffer = Arc::new(Buffer::new(1));
        assert!(buffer.put(blank()?, false));
        buffer.end();
        let shown = search(&buffer, 1, true).into_iter().collect::<Vec<_>>();
        assert_eq!(shown.len(), 1);
        assert_eq!(
            shown[0].1.as_ref().map(Mat::size).transpose()?,
            Some(Size::new(64, 48))
        );
        Ok(())
    }

    #[test]
    fn camera_without_motion_jpeg_gives_what_it_has() -> Result<()> {
        let mut camera = Fake::new(&[(YUYV, &[(640, 480, 30.0), (800, 600, 15.0)])]);
        assert_eq!(
            request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?,
            Size::new(800, 600)
        );
        assert_eq!(camera.format, YUYV);
        Ok(())
    }

    #[test]
    fn camera_with_motion_jpeg_alone_is_asked_once() -> Result<()> {
        let mut camera = Fake::new(&[(MOTION_JPEG, &[(640, 480, 30.0), (1920, 1080, 30.0)])]);
        assert_eq!(request_size(&mut camera, CAMERA_SIZE, CAMERA_RATE)?, CAMERA_SIZE);
        assert_eq!(
            request_size(&mut camera, Size::new(3840, 2160), CAMERA_RATE)?,
            Size::new(1920, 1080)
        );
        Ok(())
    }

    /// A camera or file that has the frames of a list, `Ok(false)` being one that it has not, and none
    /// after the last. It counts how often it is asked, and how often it is switched off and on.
    struct Listed {
        frames: VecDeque<Result<bool>>,
        asked: u32,
        rests: u32,
        wakes: u32,
        /// Whether it is on: it is asked for no frame while it is not
        on: bool,
    }

    impl Listed {
        fn new(frames: impl IntoIterator<Item = Result<bool>>) -> Self {
            Self {
                frames: frames.into_iter().collect(),
                asked: 0,
                rests: 0,
                wakes: 0,
                on: true,
            }
        }
    }

    impl Frames for Listed {
        fn next_frame(&mut self) -> Result<Option<Mat>> {
            assert!(self.on, "a camera that rests is asked for a frame");
            self.asked += 1;
            Ok(match self.frames.pop_front().transpose()? {
                Some(true) => Some(Mat::new_rows_cols_with_default(1, 1, CV_8UC1, Scalar::all(0.0))?),
                _ => None,
            })
        }

        fn rest(&mut self) -> Result<()> {
            assert!(self.on, "a camera that rests is switched off again");
            (self.rests, self.on) = (self.rests + 1, false);
            Ok(())
        }

        fn wake(&mut self) -> Result<()> {
            assert!(!self.on, "a camera that is on is switched on");
            (self.wakes, self.on) = (self.wakes + 1, true);
            Ok(())
        }
    }

    #[test]
    fn camera_rests_when_it_has_taken_frames_for_long_enough() -> Result<()> {
        let (dropped, stop) = (AtomicU64::new(0), AtomicBool::new(false));
        let listed = || Listed::new([Ok(true), Ok(true), Ok(true)]);
        // one that is not to rest for an hour takes its frames without a rest
        let (mut camera, buffer) = (listed(), Buffer::new(8));
        let rest = Rest::new(Duration::from_secs(3600), Duration::from_millis(1));
        assert_eq!(
            capture_frames(&mut camera, &buffer, false, &dropped, &stop, Some(&rest))?,
            3
        );
        assert_eq!((camera.asked, camera.rests, camera.wakes), (4, 0, 0));
        // one that is to rest at once does before each frame it is asked for, is on again for every one
        // of them, and loses none
        let (mut camera, buffer) = (listed(), Buffer::new(8));
        let rest = Rest::new(Duration::ZERO, Duration::from_millis(1));
        assert_eq!(
            capture_frames(&mut camera, &buffer, false, &dropped, &stop, Some(&rest))?,
            3
        );
        assert_eq!((camera.asked, camera.rests, camera.wakes), (4, 4, 4));
        assert_eq!((buffer.waiting(), rest.until()), (3, None));
        Ok(())
    }

    #[test]
    fn camera_that_rests_is_not_waited_for_when_the_run_is_stopped() -> Result<()> {
        let (dropped, stop) = (AtomicU64::new(0), AtomicBool::new(false));
        let (mut camera, buffer) = (Listed::new([Ok(true)]), Buffer::new(8));
        // a rest of an hour, which begins at once
        let rest = Rest::new(Duration::ZERO, Duration::from_secs(3600));
        let begun = Instant::now();
        let taken = thread::scope(|scope| {
            let taking =
                scope.spawn(|| capture_frames(&mut camera, &buffer, true, &dropped, &stop, Some(&rest)));
            // whoever waits for the frames is told until when there are none
            let patience = Instant::now() + Duration::from_secs(10);
            while rest.until().is_none() && Instant::now() < patience {
                thread::sleep(Duration::from_millis(1));
            }
            let until = rest.until().expect("a camera that rests");
            assert!(until > begun + Duration::from_secs(3590));
            stop.store(true, Ordering::Relaxed);
            taking.join().expect("the taking of the frames")
        })?;
        // it was not switched on again, nor asked for a frame, and the buffer is ended
        assert_eq!(taken, 0);
        assert_eq!((camera.asked, camera.rests, camera.wakes), (0, 1, 0));
        assert!(begun.elapsed() < Duration::from_secs(60));
        assert_eq!((rest.until(), buffer.state().closed), (None, true));
        Ok(())
    }

    #[test]
    fn rest_is_for_a_camera_and_in_minutes() {
        let parse = |arguments: &[&str]| {
            let mut command = vec!["qqcode"];
            command.extend(arguments);
            Cli::try_parse_from(command)
        };
        let cli = parse(&[]).unwrap();
        assert_eq!((cli.rest_every, cli.rest_for), (None, 5));
        assert!(rest_of(&cli, true).unwrap().is_none());
        // five minutes of rest unless it is told how many
        let cli = parse(&["--rest-every", "30"]).unwrap();
        let rest = rest_of(&cli, true).unwrap().expect("a rest");
        assert_eq!(
            (rest.every, rest.lasts, rest.until()),
            (Duration::from_secs(1800), Duration::from_secs(300), None)
        );
        let cli = parse(&["--rest-every", "12", "--rest-for", "3"]).unwrap();
        let rest = rest_of(&cli, true).unwrap().expect("a rest");
        assert_eq!(
            (rest.every, rest.lasts),
            (Duration::from_secs(720), Duration::from_secs(180))
        );
        // a file has no camera to rest
        let cli = parse(&["show.mp4", "--rest-every", "30"]).unwrap();
        let error = rest_of(&cli, false).err().expect("an error").to_string();
        assert_eq!(error, "--rest-every is for a camera, which show.mp4 is not");
        // how long it rests says nothing without how often
        assert!(parse(&["--rest-for", "3"]).is_err());
        for wrong in [
            &["--rest-every", "0"][..],
            &["--rest-every", "1441"],
            &["--rest-every", "half an hour"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
        assert!(parse(&["--rest-every", "30", "--rest-for", "0"]).is_err());
    }

    #[test]
    fn spans_of_time_are_said_in_minutes_and_seconds() {
        let said = |seconds: f64| span(Duration::from_secs_f64(seconds));
        assert_eq!(said(300.0), "5 minutes");
        assert_eq!(said(60.0), "1 minute");
        assert_eq!(said(252.0), "4 min 12 s");
        assert_eq!(said(48.2), "48 s");
        assert_eq!(said(59.6), "1 minute");
        assert_eq!(said(0.0), "0 s");
    }

    #[test]
    fn camera_that_misses_frames_is_asked_for_the_next_and_a_file_has_ended() -> Result<()> {
        let listed = || Listed::new([Ok(true), Ok(false), Ok(false), Ok(true)]);
        let (dropped, stop) = (AtomicU64::new(0), AtomicBool::new(false));
        // a camera goes on after the two frames that it has not, until it has none time after time
        let (mut camera, buffer) = (listed(), Buffer::new(8));
        assert_eq!(
            capture_frames(&mut camera, &buffer, true, &dropped, &stop, None)?,
            2
        );
        assert_eq!(camera.asked, 4 + CAMERA_MISSES);
        assert_eq!((buffer.waiting(), buffer.state().closed), (2, true));
        // a file is asked no more where it has none
        let (mut file, buffer) = (listed(), Buffer::new(8));
        assert_eq!(
            capture_frames(&mut file, &buffer, false, &dropped, &stop, None)?,
            1
        );
        assert_eq!(file.asked, 2);
        assert_eq!((buffer.waiting(), buffer.state().closed), (1, true));
        Ok(())
    }

    #[test]
    fn error_of_the_camera_ends_the_buffer() {
        let mut camera = Listed::new([Ok(true), Err(anyhow!("unplugged")), Ok(true)]);
        let (buffer, dropped, stop) = (Buffer::new(8), AtomicU64::new(0), AtomicBool::new(false));
        let error = capture_frames(&mut camera, &buffer, true, &dropped, &stop, None).unwrap_err();
        assert_eq!((error.to_string().as_str(), camera.asked), ("unplugged", 2));
        // or the threads that search the frames would wait for more of them without end; the frame
        // before the error is theirs still
        assert!(buffer.state().closed);
        assert_eq!(buffer.take().map(|(number, _)| number), Some(1));
        assert!(buffer.take().is_none());
    }

    #[test]
    fn camera_size_is_refused_for_a_file() {
        let error = open("recording.mp4", Some(Size::new(1920, 1080)), None).unwrap_err();
        assert!(
            error.to_string().contains("--camera-size is for a camera"),
            "{error}"
        );
    }

    #[test]
    fn camera_rate_is_refused_for_a_file() {
        let error = open("recording.mp4", None, Some(60)).unwrap_err();
        assert!(
            error.to_string().contains("--camera-rate is for a camera"),
            "{error}"
        );
    }

    #[test]
    fn camera_is_asked_for_the_rate_that_is_wanted() -> Result<()> {
        // a camera that has sixty frames a second of its smaller sizes and thirty of its largest
        let fast = || {
            Fake::new(&[
                (YUYV, &[(640, 480, 30.0), (1280, 720, 10.0), (1920, 1080, 5.0)]),
                (
                    MOTION_JPEG,
                    &[(640, 480, 60.0), (1280, 720, 60.0), (1920, 1080, 30.0)],
                ),
            ])
        };
        let mut camera = fast();
        let size = Size::new(1280, 720);
        assert_eq!(request_size(&mut camera, size, 60.0)?, size);
        assert_eq!((camera.format, camera.rate), (MOTION_JPEG, 60.0));
        // thirty unless more are asked for, and fewer where fewer are
        let mut camera = fast();
        assert_eq!(request_size(&mut camera, size, CAMERA_RATE)?, size);
        assert_eq!(camera.rate, 30.0);
        let mut camera = fast();
        assert_eq!(request_size(&mut camera, size, 20.0)?, size);
        assert_eq!((camera.format, camera.rate), (MOTION_JPEG, 20.0));
        // no more than the camera has of the size
        let mut camera = fast();
        assert_eq!(request_size(&mut camera, CAMERA_SIZE, 60.0)?, CAMERA_SIZE);
        assert_eq!((camera.format, camera.rate), (MOTION_JPEG, 30.0));
        Ok(())
    }

    #[test]
    fn rate_that_the_camera_has_not_is_remarked_on() {
        let note = other_rate(60, 30.0).expect("a note");
        assert!(
            note.contains("it has no 60 frames a second of this size"),
            "{note}"
        );
        assert_eq!(other_rate(30, 30.0), None);
        // a camera says 29.97 for thirty
        assert_eq!(other_rate(30, 29.97), None);
        // and one that says nothing is said nothing of
        assert_eq!(other_rate(60, 0.0), None);
    }

    #[test]
    fn rate_of_the_camera_is_a_number_of_frames() {
        let parse =
            |rate: &str| Cli::try_parse_from(["qqcode", "--camera-rate", rate]).map(|cli| cli.camera_rate);
        assert_eq!(parse("60").unwrap(), Some(60));
        assert_eq!(parse("1").unwrap(), Some(1));
        assert_eq!(Cli::try_parse_from(["qqcode"]).unwrap().camera_rate, None);
        for wrong in ["0", "1001", "-30", "29.97", "fast"] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn sizes_are_width_x_height() {
        assert_eq!(parse_size("1920x1080"), Ok(Size::new(1920, 1080)));
        assert_eq!(parse_size(" 640 X 480 "), Ok(Size::new(640, 480)));
        for wrong in ["1920", "1920x", "0x1080", "1920x-1080", "wide x high"] {
            assert!(parse_size(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn camera_is_the_first_one_unless_another_input_is_named() {
        assert_eq!(Cli::try_parse_from(["qqcode"]).unwrap().input, "0");
        let cli = Cli::try_parse_from(["qqcode", "show.mp4", "-o", "file", "--preview"]).unwrap();
        assert_eq!((cli.input.as_str(), cli.preview), ("show.mp4", true));
        assert_eq!(cli.output, Some(PathBuf::from("file")));
    }

    #[test]
    fn numbers_are_said_with_what_they_count() {
        assert_eq!(
            (count(1, "byte"), count(2, "byte")),
            ("1 byte".to_owned(), "2 bytes".to_owned())
        );
    }

    #[test]
    fn camera_is_asked_for_the_height_that_is_wanted() {
        // a camera with two sizes of the same width: only the height tells them apart
        let modes: &[Mode] = &[(640, 480, 30.0), (1280, 720, 30.0), (1280, 1024, 30.0)];
        let mut camera = Fake::new(&[(MOTION_JPEG, modes)]);
        let size = request_size(&mut camera, Size::new(1280, 720), CAMERA_RATE).unwrap();
        assert_eq!(size, Size::new(1280, 720));
        let size = request_size(&mut camera, Size::new(1280, 1024), CAMERA_RATE).unwrap();
        assert_eq!(size, Size::new(1280, 1024));
    }

    #[test]
    fn motion_jpeg_is_named_as_cameras_name_it() {
        // The four characters M, J, P, G with the first in the lowest byte, which is 0x47504a4d: the
        // number that a camera answers with when it is asked for its format, and that it is told.
        assert_eq!(MOTION_JPEG, 1_196_444_237.0);
        assert_eq!(MOTION_JPEG as u32 & 0xff, u32::from(b'M'));
    }

    #[test]
    fn share_of_a_file_is_said_in_tenths_and_not_rounded_up() {
        assert_eq!(share(0, 12345), "0.0 %");
        assert_eq!(share(2048, 12345), "16.5 %");
        assert_eq!(share(6173, 12345), "50.0 %");
        // all but a byte is not all
        assert_eq!(share(12344, 12345), "99.9 %");
        assert_eq!(share(12345, 12345), "100.0 %");
        assert_eq!(share(0, 0), "100.0 %");
        // the longest file that is taken, and numbers that do not fit when multiplied
        assert_eq!(share(1 << 39, 1 << 40), "50.0 %");
        assert_eq!(share(u64::MAX - 1, u64::MAX), "99.9 %");
    }

    #[test]
    fn progress_says_how_much_of_the_file_has_arrived() -> Result<()> {
        use qqcode::fountain::Encoder;
        use qqcode::packet::Frame;

        let mut pipeline = Pipeline::new();
        assert_eq!(progress(&pipeline), "no code of qqcode-show read");
        // a file of four packets of 5000 bytes and three packets of it
        let file = (0..20_000u32).map(|at| (at * 7) as u8).collect::<Vec<_>>();
        let origin = Origin::of(&file);
        let encoder = Encoder::new(&file, origin.checksum, 5000);
        let found = |frame: Frame| {
            vec![Found {
                outline: [opencv::core::Point2f::default(); 4],
                modules: 128,
                frame: Some(frame),
                wrong: 0.0,
            }]
        };
        let name = "notes.bin".to_owned();
        pipeline.take(found(Frame::Start { origin, name }))?;
        assert_eq!(progress(&pipeline), "0 of 20000 bytes (0.0 %)");
        for (sequence, said) in [
            (0, "5000 of 20000 bytes (25.0 %), 1 of 4 packets"),
            (2, "10000 of 20000 bytes (50.0 %), 2 of 4 packets"),
            (3, "15000 of 20000 bytes (75.0 %), 3 of 4 packets"),
        ] {
            let bytes = encoder.packet(0, sequence);
            pipeline.take(found(Frame::Packet {
                origin,
                block: 0,
                sequence,
                bytes,
            }))?;
            assert_eq!(progress(&pipeline), said);
        }
        Ok(())
    }

    #[test]
    fn pace_is_what_arrived_in_the_last_seconds() {
        let begin = Instant::now();
        let at = |seconds: f64| begin + Duration::from_secs_f64(seconds);
        let mut pace = Pace::default();
        assert_eq!(pace.say(), "0.0 kB a second");
        pace.take(at(0.0), 0);
        assert_eq!(pace.say(), "0.0 kB a second");
        // a packet of 4000 bytes four times a second
        for step in 1..=8 {
            pace.take(at(0.25 * step as f64), 4000 * step);
        }
        assert_eq!(pace.say(), "16.0 kB a second");
        // every other packet missed from here on: half of that, once the five seconds are those
        for step in 9..=40 {
            pace.take(at(0.25 * step as f64), 32_000 + 4000 * ((step - 8) / 2));
        }
        assert_eq!(pace.say(), "8.0 kB a second");
        // and frames that bring nothing bring it down to nothing
        for step in 41..=61 {
            pace.take(at(0.25 * step as f64), 96_000);
        }
        assert_eq!(pace.say(), "0.0 kB a second");
        // a file that is begun anew is taken from where it begins
        pace.take(at(16.0), 1000);
        assert_eq!(pace.say(), "0.0 kB a second");
        pace.take(at(17.0), 3500);
        assert_eq!(pace.say(), "2.5 kB a second");
    }

    #[test]
    fn preview_keeps_the_codes_that_were_read_while_the_page_changes() {
        let sight = |kind| Survey {
            codes: vec![qqcode::Sighting {
                outline: [opencv::core::Point2f::default(); 4],
                kind,
                modules: 80,
                module_size: 15.0,
                wrong: 0.0,
            }],
        };
        let (read, unread, nothing) = (sight(Kind::Piece), sight(Kind::Unread), Survey::default());
        let begin = Instant::now();
        let at = |milliseconds: u64| begin + Duration::from_millis(milliseconds);
        let mut steady = Steady::default();
        // while nothing was read yet, a frame is shown as it is
        steady.take(&unread, at(0));
        assert_eq!(steady.show(&unread, at(0)), &unread);
        steady.take(&read, at(100));
        assert_eq!(steady.show(&read, at(100)), &read);
        // the frame that is taken while the page changes, and one with nothing in it
        steady.take(&unread, at(170));
        assert_eq!(steady.show(&unread, at(170)), &read);
        assert_eq!(steady.show(&nothing, at(240)), &read);
        // but a page that is not read for half a second is shown as that
        assert_eq!(steady.show(&unread, at(599)), &read);
        assert_eq!(steady.show(&unread, at(600)), &unread);
        assert_eq!(steady.show(&nothing, at(600)), &nothing);
        // another code that is read comes at once
        let other = sight(Kind::Start);
        steady.take(&other, at(700));
        assert_eq!(steady.show(&other, at(700)), &other);
        assert_eq!(steady.show(&unread, at(750)), &other);
    }

    #[test]
    fn clock_is_the_date_and_the_time_of_day() {
        let said = |seconds| {
            let (date, time) = clock(seconds);
            format!("{date} {time}")
        };
        assert_eq!(said(0), "1970-01-01 00:00:00");
        assert_eq!(said(1_795_963_508), "2026-11-29 14:45:08");
        // the day that a leap year adds, and the year that is none though it is divided by four
        assert_eq!(said(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(said(951_868_800), "2000-03-01 00:00:00");
        assert_eq!(said(4_107_542_399), "2100-02-28 23:59:59");
        assert_eq!(said(4_107_542_400), "2100-03-01 00:00:00");
    }

    /// A frame with a matrix in it, read or not, as the pipeline says what it made out.
    fn sighted(kind: Kind, wrong: f32, left: f32) -> Survey {
        // what is not read is taken for a matrix of more tiles, going by its finder patterns
        let (modules, module_size) = match kind {
            Kind::Unread => (152, 8.0),
            _ => (144, 8.7),
        };
        let corner = |x: f32, y: f32| opencv::core::Point2f::new(x, y);
        Survey {
            codes: vec![qqcode::Sighting {
                outline: [
                    corner(left, 235.4),
                    corner(1210.0, 188.0),
                    corner(1244.0, 852.0),
                    corner(35.0, 873.0),
                ],
                kind,
                modules,
                module_size,
                wrong,
            }],
        }
    }

    #[test]
    fn stretch_says_how_the_frames_were_read() {
        let mut stretch = Stretch::default();
        assert_eq!(stretch.say(), "0 frames, 0 with the page, 0 read, 0 new");
        // nothing in view, then a matrix that is not read: where it is, and nothing of what was put right
        stretch.take(Outcome::NoCode, &Survey::default());
        stretch.take(Outcome::Unread, &sighted(Kind::Unread, 0.0, 20.0));
        assert_eq!(
            stretch.say(),
            "2 frames, 1 with the page, 0 read, 0 new | 8.0 px a tile | corners (20,235) (1210,188) (1244,852) \
             (35,873)"
        );
        // read twice, the second time for nothing new, and not read after that: the corners are those of
        // the frame that was read last, and the pixels to a tile those of the frames that were read
        stretch.take(Outcome::Packet { new: true }, &sighted(Kind::Piece, 0.08, 33.0));
        stretch.take(Outcome::Packet { new: false }, &sighted(Kind::Piece, 0.13, 34.0));
        stretch.take(Outcome::Unread, &sighted(Kind::Unread, 0.0, 20.0));
        assert_eq!(
            stretch.say(),
            "5 frames, 4 with the page, 2 read, 1 new | 10.5 % put right, 13.0 % at most | 8.7 px a tile | \
             corners (34,235) (1210,188) (1244,852) (35,873)"
        );
    }

    #[test]
    fn watch_keeps_a_line_a_minute_and_the_frames_after_it() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("qqcode-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let begin = Instant::now();
        let at = |seconds: u64| begin + Duration::from_secs(seconds);
        let frame = Mat::new_rows_cols_with_default(48, 64, CV_8UC3, Scalar::all(240.0))?;
        let read = sighted(Kind::Piece, 0.08, 33.0);
        let new = Outcome::Packet { new: true };
        let lines = || fs::read_to_string(dir.join("watch.log"));
        let pictures = || -> Result<Vec<String>> {
            let mut names = Vec::new();
            for entry in fs::read_dir(&dir)? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if name.ends_with(".png") {
                    names.push(name);
                }
            }
            names.sort();
            Ok(names)
        };

        // the directory is made, with what leads to it
        let mut watch = Watch::open(&dir.join("of").join("a run"), begin)?;
        assert!(dir.join("of").join("a run").join("watch.log").exists());
        watch.line(at(1), After::End)?;
        let mut watch = Watch::open(&dir, begin)?;
        // nothing is written before the minute is over, and no frame is kept
        watch.take(at(0), new, &read, Some(&frame))?;
        watch.take(at(59), Outcome::NoCode, &Survey::default(), Some(&frame))?;
        assert_eq!((lines()?.as_str(), pictures()?.len()), ("", 0));
        // the frame that ends the minute is of it, and the two after it are kept
        watch.take(at(60), new, &read, Some(&frame))?;
        let said = lines()?;
        let (clock, rest) = said.split_once(" UTC | ").expect("a time");
        assert_eq!(clock.len(), "2026-11-29 14:45:08".len(), "{said}");
        let name = format!(
            "{}-{}",
            &clock[..10].replace('-', ""),
            &clock[11..].replace(':', "")
        );
        assert_eq!(
            rest,
            format!(
                "3 frames, 2 with the page, 2 read, 2 new | 8.0 % put right, 8.0 % at most | 8.7 px a tile | \
                 corners (33,235) (1210,188) (1244,852) (35,873) | the frames after it: {name}-1.png, \
                 {name}-2.png\n"
            )
        );
        assert_eq!(pictures()?.len(), 0);
        // a frame that did not come along is not one of the two
        watch.take(at(61), new, &read, None)?;
        watch.take(at(62), new, &read, Some(&frame))?;
        watch.take(at(63), new, &read, Some(&frame))?;
        watch.take(at(64), new, &read, Some(&frame))?;
        assert_eq!(pictures()?, [format!("{name}-1.png"), format!("{name}-2.png")]);
        let kept = imgcodecs::imread_def(dir.join(format!("{name}-2.png")))?;
        assert_eq!(kept.size()?, Size::new(64, 48));
        // the minute that the run ends in has its line, and no frames after it; a stretch without a
        // frame has none
        watch.line(at(70), After::End)?;
        watch.line(at(80), After::End)?;
        let said = lines()?;
        let last = said.lines().collect::<Vec<_>>();
        assert_eq!(last.len(), 2, "{said}");
        assert!(
            last[1].ends_with(
                "| 4 frames, 4 with the page, 4 read, 4 new | 8.0 % put right, 8.0 % at most | 8.7 px a tile | \
                 corners (33,235) (1210,188) (1244,852) (35,873) | the run ends"
            ),
            "{said}"
        );
        // the next run goes on below what is there
        drop(watch);
        let mut watch = Watch::open(&dir, begin)?;
        watch.take(at(0), Outcome::NoCode, &Survey::default(), None)?;
        watch.line(at(5), After::End)?;
        let said = lines()?;
        assert_eq!(said.lines().count(), 3, "{said}");
        assert!(
            said.ends_with("| 1 frame, 0 with the page, 0 read, 0 new | the run ends\n"),
            "{said}"
        );
        // A camera that rests ends the stretch at hand, and no frame is kept after it. The next stretch
        // begins with the first frame that the camera takes then: the rest is not of its minute.
        let mut watch = Watch::open(&dir, begin)?;
        watch.take(at(100), new, &read, Some(&frame))?;
        watch.take(at(130), new, &read, Some(&frame))?;
        watch.line(at(131), After::Rest)?;
        watch.take(at(431), new, &read, Some(&frame))?;
        watch.take(at(490), new, &read, Some(&frame))?;
        let said = lines()?;
        assert_eq!((said.lines().count(), pictures()?.len()), (4, 2), "{said}");
        assert!(
            said.ends_with("| 2 frames, 2 with the page, 2 read, 2 new | 8.0 % put right, 8.0 % at most | 8.7 px a tile | corners (33,235) (1210,188) (1244,852) (35,873) | the camera rests\n"),
            "{said}"
        );
        watch.take(at(491), new, &read, Some(&frame))?;
        assert_eq!(lines()?.lines().count(), 5);
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn watch_is_a_directory_that_is_named() {
        assert_eq!(Cli::try_parse_from(["qqcode"]).unwrap().watch, None);
        let cli = Cli::try_parse_from(["qqcode", "--watch", "seen"]).unwrap();
        assert_eq!(cli.watch, Some(PathBuf::from("seen")));
        assert!(Cli::try_parse_from(["qqcode", "--watch"]).is_err());
    }

    #[test]
    fn frame_that_the_buffer_has_no_room_for_is_dropped() -> Result<()> {
        let frame = || Mat::new_rows_cols_with_default(1, 1, CV_8UC1, Scalar::all(0.0));
        // room for two, and a camera, which does not wait for more
        let buffer = Buffer::new(2);
        assert!(buffer.put(frame()?, false) && buffer.put(frame()?, false));
        assert!(!buffer.put(frame()?, false));
        assert_eq!(buffer.waiting(), 2);
        // the frame that was dropped has no number: the next that is put in is the third
        assert_eq!(buffer.take().map(|(number, _)| number), Some(1));
        assert!(buffer.put(frame()?, false));
        assert_eq!(buffer.take().map(|(number, _)| number), Some(2));
        assert_eq!(buffer.take().map(|(number, _)| number), Some(3));
        assert_eq!(buffer.waiting(), 0);
        Ok(())
    }
}
