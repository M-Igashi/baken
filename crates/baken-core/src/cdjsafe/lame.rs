//! LAME, the MP3 encoder, loaded at run time (issue #415, decision 2 of
//! #410): `libmp3lame` is LGPL, so baken does not link it; the shared library
//! on the machine is opened when the first MP3 is to be written.

use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, RwLock};

use super::transcode::{SAFE_BITRATE_KBPS, SAFE_SAMPLE_RATE};

/// LAME's own encoder delay in samples, which every timing here assumes
/// (`OUTPUT_LEAD` in `transcode.rs`). A library that says otherwise is not
/// used.
const ENCODER_DELAY: c_int = 576;

/// What [`Encoder::encode`] takes as full scale.
pub(super) const FULL_SCALE: f32 = 32768.0;

/// `MPEG_mode` in `lame.h`.
const JOINT_STEREO: c_int = 1;
const MONO: c_int = 3;

type Handle = *mut c_void;
type Setter = unsafe extern "C" fn(Handle, c_int) -> c_int;
type Report = unsafe extern "C" fn(*const c_char, *mut c_void);

struct Api {
    version: String,
    init: unsafe extern "C" fn() -> Handle,
    close: unsafe extern "C" fn(Handle) -> c_int,
    set_num_channels: Setter,
    set_in_samplerate: Setter,
    set_out_samplerate: Setter,
    set_brate: Setter,
    set_mode: Setter,
    set_write_vbr_tag: Setter,
    set_disable_reservoir: Setter,
    set_write_id3tag_automatic: unsafe extern "C" fn(Handle, c_int),
    set_errorf: unsafe extern "C" fn(Handle, Report) -> c_int,
    set_debugf: unsafe extern "C" fn(Handle, Report) -> c_int,
    set_msgf: unsafe extern "C" fn(Handle, Report) -> c_int,
    init_params: unsafe extern "C" fn(Handle) -> c_int,
    get_encoder_delay: unsafe extern "C" fn(Handle) -> c_int,
    encode: unsafe extern "C" fn(Handle, *const f32, *const f32, c_int, *mut u8, c_int) -> c_int,
    flush: unsafe extern "C" fn(Handle, *mut u8, c_int) -> c_int,
    get_lametag_frame: unsafe extern "C" fn(Handle, *mut u8, usize) -> usize,
    /// Keeps the functions above loaded.
    _library: libloading::Library,
}

/// LAME reports through `printf`-style callbacks that default to stderr; the
/// library never prints, so they go nowhere. The second argument is a
/// `va_list`, which is never read.
unsafe extern "C" fn quiet(_format: *const c_char, _args: *mut c_void) {}

static OVERRIDE: RwLock<Option<PathBuf>> = RwLock::new(None);
static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();

/// LAME sets up shared tables the first time an encoder is made, without a
/// lock of its own.
static SETUP: Mutex<()> = Mutex::new(());

/// Where to load `libmp3lame` from instead of the usual places. A front-end
/// bundling the library calls this once at launch, before the first
/// transcode.
pub fn set_libmp3lame(path: impl Into<PathBuf>) {
    *OVERRIDE.write().unwrap() = Some(path.into());
}

#[cfg(target_os = "macos")]
const NAMES: &[&str] = &["libmp3lame.0.dylib", "libmp3lame.dylib"];
#[cfg(all(unix, not(target_os = "macos")))]
const NAMES: &[&str] = &["libmp3lame.so.0", "libmp3lame.so"];
#[cfg(windows)]
const NAMES: &[&str] = &["libmp3lame-0.dll", "libmp3lame.dll", "mp3lame.dll"];

/// Library directories the loader does not search by itself: Homebrew on
/// Apple silicon and Linux, MacPorts.
#[cfg(unix)]
const DIRS: &[&str] = &[
    "/opt/homebrew/lib",
    "/usr/local/lib",
    "/opt/local/lib",
    "/home/linuxbrew/.linuxbrew/lib",
];

#[cfg(unix)]
fn open() -> std::result::Result<libloading::Library, String> {
    let mut places: Vec<PathBuf> = NAMES.iter().map(PathBuf::from).collect();
    for dir in DIRS {
        places.extend(NAMES.iter().map(|n| PathBuf::from(dir).join(n)));
    }
    // SAFETY: loading a library runs its initialisers; libmp3lame has none
    // that touch this process's state.
    places
        .iter()
        .find_map(|p| unsafe { libloading::Library::new(p) }.ok())
        .ok_or_else(|| "libmp3lame was not found".to_string())
}

/// Only next to the executable and in the system directories, never the
/// working directory or `PATH`. "Next to the executable" is also the folder
/// of the real file when `baken.exe` was started through a symbolic link,
/// which is how winget installs a portable package (issue #418).
#[cfg(windows)]
fn open() -> std::result::Result<libloading::Library, String> {
    use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS};
    // `canonicalize` answers `\\?\C:\...`; hand the loader the plain form.
    let real_dir = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|exe| exe.parent()?.to_str().map(str::to_owned))
        .map(|dir| match dir.strip_prefix(r"\\?\") {
            Some(plain) if !plain.starts_with("UNC") => PathBuf::from(plain),
            _ => PathBuf::from(dir),
        });
    // SAFETY: as above.
    NAMES
        .iter()
        .find_map(|n| {
            unsafe { Library::load_with_flags(*n, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) }.ok()
        })
        .or_else(|| {
            let dir = real_dir?;
            NAMES
                .iter()
                .find_map(|n| unsafe { Library::new(dir.join(n)) }.ok())
        })
        .map(Into::into)
        .ok_or_else(|| "libmp3lame was not found".to_string())
}

fn load() -> std::result::Result<Api, String> {
    let library = match OVERRIDE.read().unwrap().as_ref() {
        // SAFETY: as in `open`.
        Some(path) => unsafe { libloading::Library::new(path) }
            .map_err(|e| format!("{} could not be loaded: {e}", path.display()))?,
        None => open()?,
    };
    macro_rules! symbol {
        ($name:literal) => {
            // SAFETY: the types are those of `lame.h`, the same since LAME
            // 3.98.
            *unsafe { library.get(concat!($name, "\0").as_bytes()) }
                .map_err(|_| format!("libmp3lame has no {}", $name))?
        };
    }
    let get_lame_version: unsafe extern "C" fn() -> *const c_char = symbol!("get_lame_version");
    // SAFETY: returns a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(get_lame_version()) }
        .to_string_lossy()
        .into_owned();
    Ok(Api {
        version,
        init: symbol!("lame_init"),
        close: symbol!("lame_close"),
        set_num_channels: symbol!("lame_set_num_channels"),
        set_in_samplerate: symbol!("lame_set_in_samplerate"),
        set_out_samplerate: symbol!("lame_set_out_samplerate"),
        set_brate: symbol!("lame_set_brate"),
        set_mode: symbol!("lame_set_mode"),
        set_write_vbr_tag: symbol!("lame_set_bWriteVbrTag"),
        set_disable_reservoir: symbol!("lame_set_disable_reservoir"),
        set_write_id3tag_automatic: symbol!("lame_set_write_id3tag_automatic"),
        set_errorf: symbol!("lame_set_errorf"),
        set_debugf: symbol!("lame_set_debugf"),
        set_msgf: symbol!("lame_set_msgf"),
        init_params: symbol!("lame_init_params"),
        get_encoder_delay: symbol!("lame_get_encoder_delay"),
        encode: symbol!("lame_encode_buffer_float"),
        flush: symbol!("lame_encode_flush"),
        get_lametag_frame: symbol!("lame_get_lametag_frame"),
        _library: library,
    })
}

fn api() -> Result<&'static Api> {
    API.get_or_init(load).as_ref().map_err(|e| anyhow!("{e}"))
}

/// LAME's version when the library can be loaded, the reason when not.
pub fn lame_version() -> std::result::Result<&'static str, &'static str> {
    match API.get_or_init(load) {
        Ok(api) => Ok(&api.version),
        Err(e) => Err(e),
    }
}

/// One MP3 stream in the CDJ-safe profile: 320 kbps CBR at 44.1 kHz, joint
/// stereo or mono, bit reservoir on, LAME's default quality, which is how
/// ffmpeg's `libmp3lame` wrapper set it up before, plus LAME's own `Info`
/// frame.
pub(super) struct Encoder {
    api: &'static Api,
    handle: Handle,
    buffer: Vec<u8>,
}

impl Encoder {
    pub(super) fn new(channels: usize) -> Result<Self> {
        let api = api()?;
        let _setup = SETUP.lock().unwrap();
        // SAFETY: `handle` is LAME's own and is closed in `drop`.
        let handle = unsafe { (api.init)() };
        if handle.is_null() {
            bail!("LAME could not start an encoder");
        }
        let encoder = Self {
            api,
            handle,
            buffer: Vec::new(),
        };
        let (count, mode) = match channels {
            1 => (1, MONO),
            2 => (2, JOINT_STEREO),
            n => bail!("an MP3 has one or two channels, not {n}"),
        };
        // SAFETY: setters on a live handle, before `lame_init_params`.
        let ready = unsafe {
            (api.set_errorf)(handle, quiet);
            (api.set_debugf)(handle, quiet);
            (api.set_msgf)(handle, quiet);
            (api.set_num_channels)(handle, count);
            (api.set_mode)(handle, mode);
            (api.set_in_samplerate)(handle, SAFE_SAMPLE_RATE as c_int);
            (api.set_out_samplerate)(handle, SAFE_SAMPLE_RATE as c_int);
            (api.set_brate)(handle, SAFE_BITRATE_KBPS as c_int);
            (api.set_disable_reservoir)(handle, 0);
            (api.set_write_vbr_tag)(handle, 1);
            (api.set_write_id3tag_automatic)(handle, 0);
            (api.init_params)(handle)
        };
        if ready < 0 {
            bail!("LAME refused the 320 kbps, 44.1 kHz settings");
        }
        // SAFETY: a getter on a live handle.
        let delay = unsafe { (api.get_encoder_delay)(handle) };
        if delay != ENCODER_DELAY {
            bail!(
                "{} has an encoder delay of {delay} samples, not {ENCODER_DELAY}",
                api.version
            );
        }
        Ok(encoder)
    }

    /// Encode `left` and `right` (the same slice for mono) and write the
    /// frames that are complete. Full scale is ±32768.0 ([`FULL_SCALE`]):
    /// `lame_encode_buffer_float` takes the samples as they are, where the
    /// `ieee_float` call would scale ±1.0 by 32767, so a 16-bit source
    /// reaches the encoder as the integers it holds, as it did through
    /// ffmpeg.
    pub(super) fn encode(
        &mut self,
        left: &[f32],
        right: &[f32],
        out: &mut impl Write,
    ) -> Result<()> {
        // LAME takes the count as an `int`; pieces keep the buffer small too.
        for (l, r) in left.chunks(1 << 16).zip(right.chunks(1 << 16)) {
            // lame.h: 1.25 * samples + 7200 bytes hold any output
            self.buffer.resize(l.len() * 5 / 4 + 7200, 0);
            // SAFETY: both slices hold `l.len()` samples and the buffer its
            // stated length.
            let n = unsafe {
                (self.api.encode)(
                    self.handle,
                    l.as_ptr(),
                    r.as_ptr(),
                    l.len() as c_int,
                    self.buffer.as_mut_ptr(),
                    self.buffer.len() as c_int,
                )
            };
            if n < 0 {
                bail!("LAME failed to encode (code {n})");
            }
            out.write_all(&self.buffer[..n as usize])?;
        }
        Ok(())
    }

    /// Write the last frames and return the `Info` frame that belongs where
    /// the stream's first, empty frame is.
    pub(super) fn finish(mut self, out: &mut impl Write) -> Result<Vec<u8>> {
        self.buffer.resize(7200, 0);
        // SAFETY: the buffer holds its stated length.
        let n = unsafe {
            (self.api.flush)(
                self.handle,
                self.buffer.as_mut_ptr(),
                self.buffer.len() as c_int,
            )
        };
        if n < 0 {
            bail!("LAME failed to finish the stream (code {n})");
        }
        out.write_all(&self.buffer[..n as usize])?;
        let mut frame = vec![0u8; 2880];
        // SAFETY: the buffer holds its stated length; LAME returns the size
        // it needs when that is larger and writes nothing then.
        let n =
            unsafe { (self.api.get_lametag_frame)(self.handle, frame.as_mut_ptr(), frame.len()) };
        if n == 0 || n > frame.len() {
            bail!("LAME wrote no Info frame");
        }
        frame.truncate(n);
        Ok(frame)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle is live and not used again.
        unsafe { (self.api.close)(self.handle) };
    }
}
