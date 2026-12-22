//! `internalBinding('zlib')`'s codecs: a port of the compression contexts of
//! node's `src/node_zlib.cc`.
//!
//! `zlib` itself is node's own `lib/zlib.js` (`nodelib/zlib.js`): the stream
//! classes, the one-shot methods and the option checks are that file. What it
//! drives is a handle that runs a codec over one input window and one output
//! window at a time; `nodelib/internal_binding/zlib.js` is the handle class and
//! this file is the codec behind it.
//!
//! DEFLATE is C zlib (`libz-sys`, the system library where there is one, as in
//! a node built with `--shared-zlib`), because `windowBits`, `memLevel`,
//! `strategy` and preset dictionaries are its API. Brotli is the `brotli` crate
//! and zstd the C library behind `zstd`.

use crate::host::with_host;
use fusevm::Value;
use libz_sys as z;
use std::cell::RefCell;
use std::os::raw::{c_int, c_void};

/// The host functions `nodelib/internal_binding/zlib.js` is built on.
pub const BINDING: &[&str] = &[
    "open", "step", "params", "reset", "close", "crc32", "crc32c",
];

/// node's `CompressionError`: `(message, errno, code)`.
struct CodecError {
    message: String,
    errno: i32,
    code: String,
}

impl CodecError {
    fn new(message: &str, errno: i32, code: &str) -> Self {
        CodecError {
            message: message.into(),
            errno,
            code: code.into(),
        }
    }

    fn unexpected_end() -> Self {
        Self::new("unexpected end of file", z::Z_BUF_ERROR, "Z_BUF_ERROR")
    }

    fn into_value(self) -> Value {
        with_host(|h| {
            let message = h.new_str(self.message);
            let code = h.new_str(self.code);
            h.new_array(vec![message, Value::Float(self.errno as f64), code])
        })
    }
}

/// What one step left unused: `(availOut, availIn)`.
type Step = Result<(usize, usize), CodecError>;

enum Codec {
    Zlib(Box<ZlibContext>),
    BrotliEncoder(Box<BrotliEncoder>),
    BrotliDecoder(Box<BrotliDecoder>),
    ZstdEncoder(ZstdEncoder),
    ZstdDecoder(ZstdDecoder),
}

thread_local! {
    static CODECS: RefCell<Vec<Option<Codec>>> = const { RefCell::new(Vec::new()) };
}

/// Run `f` on codec `id`, or `None` when the handle is closed.
fn with_codec<T>(id: &Value, f: impl FnOnce(&mut Codec) -> T) -> Option<T> {
    let id = with_host(|h| h.to_number(id)) as usize;
    CODECS.with(|c| c.borrow_mut().get_mut(id).and_then(Option::as_mut).map(f))
}

pub fn call(method: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let undef = Value::Undef;
    let arg = |i: usize| args.get(i).unwrap_or(&undef);
    let int = |i: usize| super::arg_num(args, i) as i64;
    let outcome = |r: Option<Result<(), CodecError>>| match r {
        Some(Err(e)) => e.into_value(),
        _ => Value::Undef,
    };
    Some(Ok(match method {
        "open" => match open(args) {
            Ok(codec) => {
                let id = CODECS.with(|c| {
                    let mut codecs = c.borrow_mut();
                    let id = codecs
                        .iter()
                        .position(Option::is_none)
                        .unwrap_or(codecs.len());
                    if id == codecs.len() {
                        codecs.push(None);
                    }
                    codecs[id] = Some(codec);
                    id
                });
                Value::Float(id as f64)
            }
            Err(e) => e.into_value(),
        },
        // (id, flush, in, inOff, inLen, out, outOff, outLen)
        "step" => {
            let flush = int(1) as i32;
            let (in_off, in_len) = (int(3) as usize, int(4) as usize);
            let (out_off, out_len) = (int(6) as usize, int(7) as usize);
            let input = window(arg(2), in_off, in_len);
            let mut out = vec![0u8; out_len];
            match with_codec(arg(0), |c| c.step(flush, &input, &mut out)) {
                None => return Some(Err("Error: already finalized".into())),
                Some(Err(e)) => e.into_value(),
                Some(Ok((avail_out, avail_in))) => {
                    let wrote = &out[..out_len - avail_out];
                    super::typedarray::write_view_bytes(arg(5), out_off, wrote);
                    with_host(|h| {
                        h.new_array(vec![
                            Value::Float(avail_out as f64),
                            Value::Float(avail_in as f64),
                        ])
                    })
                }
            }
        }
        "params" => outcome(with_codec(arg(0), |c| match c {
            Codec::Zlib(c) => c.set_params(int(1) as c_int, int(2) as c_int),
            _ => Ok(()),
        })),
        "reset" => outcome(with_codec(arg(0), Codec::reset)),
        "close" => {
            let id = int(0) as usize;
            let codec = CODECS.with(|c| c.borrow_mut().get_mut(id).and_then(Option::take));
            drop(codec);
            Value::Undef
        }
        "crc32" => {
            let mut h = crc32fast::Hasher::new_with_initial(int(1) as u32);
            h.update(&checksum_bytes(arg(0)));
            Value::Float(h.finalize() as f64)
        }
        "crc32c" => Value::Float(crc32c(&checksum_bytes(arg(0)), int(1) as u32) as f64),
        _ => return None,
    }))
}

/// The elements of a parameter list: an array, or the Uint32Array node fills.
fn numbers(v: &Value) -> Vec<f64> {
    if let Some(bytes) = super::buffer::view_bytes(v) {
        return bytes
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64)
            .collect();
    }
    with_host(|h| match h.get(v) {
        Some(crate::host::JsObj::Array(items)) => items.iter().map(|v| h.to_number(v)).collect(),
        _ => Vec::new(),
    })
}

/// `len` bytes of the view `v` from `off`; an absent input is an empty one.
fn window(v: &Value, off: usize, len: usize) -> Vec<u8> {
    super::typedarray::view_bytes(v, off, len).unwrap_or_default()
}

/// The bytes a checksum runs over: a view's, or a string's UTF-8.
fn checksum_bytes(v: &Value) -> Vec<u8> {
    super::buffer::view_bytes(v).unwrap_or_else(|| with_host(|h| h.str_of(v)).into_bytes())
}

/// CRC-32C (Castagnoli, reflected 0x82F63B78) continued from `init`.
fn crc32c(data: &[u8], init: u32) -> u32 {
    !data.iter().fold(!init, |mut crc, byte| {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f6_3b78 & (crc & 1).wrapping_neg());
        }
        crc
    })
}

/// `open(kind, mode, params, dictionary, pledgedSrcSize, rejectGarbage)`.
fn open(args: &[Value]) -> Result<Codec, CodecError> {
    let undef = Value::Undef;
    let kind = super::arg_str(args, 0);
    let mode = super::arg_num(args, 1) as i32;
    let params: Vec<f64> = numbers(args.get(2).unwrap_or(&undef));
    let dictionary = super::buffer::view_bytes(args.get(3).unwrap_or(&undef)).unwrap_or_default();
    let reject_garbage = with_host(|h| h.truthy(args.get(5).unwrap_or(&undef)));
    // An unset parameter is `-1` stored into a Uint32Array.
    let set_params = || {
        params
            .iter()
            .enumerate()
            .filter(|(_, v)| **v != u32::MAX as f64)
            .map(|(k, v)| (k as i32, *v as u32))
    };
    match (kind.as_str(), mode) {
        ("zlib", _) => {
            let [window_bits, level, mem_level, strategy] = params[..] else {
                return Err(CodecError::new(
                    "Init error",
                    z::Z_STREAM_ERROR,
                    "Z_STREAM_ERROR",
                ));
            };
            Ok(Codec::Zlib(Box::new(ZlibContext::new(
                mode,
                window_bits as c_int,
                level as c_int,
                mem_level as c_int,
                strategy as c_int,
                dictionary,
                reject_garbage,
            ))))
        }
        ("brotli", BROTLI_ENCODE) => {
            let mut encoder = BrotliEncoder {
                params: set_params().collect(),
                dictionary,
                state: None,
            };
            encoder.reset()?;
            Ok(Codec::BrotliEncoder(Box::new(encoder)))
        }
        ("brotli", _) => {
            // `BrotliDecoderSetParameter`: 0 disables ring-buffer reallocation
            // (an allocation strategy), 1 permits large windows.
            if set_params().any(|(k, _)| k > 1) {
                return Err(param_failed());
            }
            let large_window = set_params().any(|(k, v)| k == 1 && v != 0);
            let mut decoder = BrotliDecoder {
                dictionary,
                large_window,
                state: None,
                last: DecodeResult::ResultSuccess,
            };
            decoder.reset();
            Ok(Codec::BrotliDecoder(Box::new(decoder)))
        }
        (_, ZSTD_COMPRESS) => {
            let pledged = args
                .get(4)
                .filter(|v| !with_host(|h| h.is_nullish(v)))
                .map(|v| with_host(|h| h.to_number(v)) as u64);
            // SAFETY: creates an owned context.
            let mut encoder = ZstdEncoder {
                ctx: unsafe { zstd_sys::ZSTD_createCCtx() },
                pledged,
            };
            for (k, v) in set_params() {
                // SAFETY: the context is live for as long as `ctx` is.
                let rc = unsafe { ZSTD_CCtx_setParameter(encoder.ctx.cast(), k, v as c_int) };
                if zstd_failed(rc) {
                    return Err(param_failed());
                }
            }
            // SAFETY: the context is live and copies the dictionary.
            let rc = unsafe {
                zstd_sys::ZSTD_CCtx_loadDictionary(
                    encoder.ctx,
                    dictionary.as_ptr().cast(),
                    dictionary.len(),
                )
            };
            if zstd_failed(rc) {
                return Err(dictionary_failed());
            }
            encoder.reset()?;
            Ok(Codec::ZstdEncoder(encoder))
        }
        _ => {
            // SAFETY: creates an owned context.
            let decoder = ZstdDecoder {
                ctx: unsafe { zstd_sys::ZSTD_createDCtx() },
                frame_done: false,
                pending: Vec::new(),
            };
            for (k, v) in set_params() {
                // SAFETY: the context is live for as long as `ctx` is.
                let rc = unsafe { ZSTD_DCtx_setParameter(decoder.ctx.cast(), k, v as c_int) };
                if zstd_failed(rc) {
                    return Err(param_failed());
                }
            }
            // SAFETY: the context is live and copies the dictionary.
            let rc = unsafe {
                zstd_sys::ZSTD_DCtx_loadDictionary(
                    decoder.ctx,
                    dictionary.as_ptr().cast(),
                    dictionary.len(),
                )
            };
            if zstd_failed(rc) {
                return Err(dictionary_failed());
            }
            Ok(Codec::ZstdDecoder(decoder))
        }
    }
}

fn param_failed() -> CodecError {
    CodecError::new(
        "Setting parameter failed",
        -1,
        "ERR_ZLIB_INITIALIZATION_FAILED",
    )
}

fn dictionary_failed() -> CodecError {
    CodecError::new(
        "Failed to load dictionary",
        -1,
        "ERR_ZLIB_DICTIONARY_LOAD_FAILED",
    )
}

impl Codec {
    fn step(&mut self, flush: i32, input: &[u8], out: &mut [u8]) -> Step {
        match self {
            Codec::Zlib(c) => c.step(flush, input, out),
            Codec::BrotliEncoder(c) => c.step(flush, input, out),
            Codec::BrotliDecoder(c) => c.step(flush, input, out),
            Codec::ZstdEncoder(c) => c.step(flush, input, out),
            Codec::ZstdDecoder(c) => c.step(flush, input, out),
        }
    }

    fn reset(&mut self) -> Result<(), CodecError> {
        match self {
            Codec::Zlib(c) => c.reset(),
            Codec::BrotliEncoder(c) => c.reset(),
            Codec::BrotliDecoder(c) => {
                c.reset();
                Ok(())
            }
            Codec::ZstdEncoder(c) => c.reset(),
            Codec::ZstdDecoder(c) => {
                c.reset();
                Ok(())
            }
        }
    }
}

// ── DEFLATE ──────────────────────────────────────────────────────────────────

// `node_zlib_mode`.
const NONE: i32 = 0;
const DEFLATE: i32 = 1;
const INFLATE: i32 = 2;
const GZIP: i32 = 3;
const GUNZIP: i32 = 4;
const DEFLATERAW: i32 = 5;
const INFLATERAW: i32 = 6;
const UNZIP: i32 = 7;
const BROTLI_ENCODE: i32 = 9;
const ZSTD_COMPRESS: i32 = 10;

const GZIP_HEADER: [u8; 2] = [0x1f, 0x8b];

/// `ZlibContext`.
struct ZlibContext {
    strm: z::z_stream,
    initialized: bool,
    err: c_int,
    mode: i32,
    window_bits: c_int,
    level: c_int,
    mem_level: c_int,
    strategy: c_int,
    dictionary: Vec<u8>,
    gzip_id_bytes_read: usize,
    reject_garbage: bool,
}

extern "C" fn zalloc(_: *mut c_void, items: z::uInt, size: z::uInt) -> *mut c_void {
    // SAFETY: plain allocation; zlib checks for null.
    unsafe { libc::calloc(items as usize, size as usize) }
}

extern "C" fn zfree(_: *mut c_void, p: *mut c_void) {
    // SAFETY: `p` came from `zalloc`.
    unsafe { libc::free(p) }
}

impl ZlibContext {
    fn new(
        mode: i32,
        window_bits: c_int,
        level: c_int,
        mem_level: c_int,
        strategy: c_int,
        dictionary: Vec<u8>,
        reject_garbage: bool,
    ) -> Self {
        let window_bits = match mode {
            GZIP | GUNZIP => window_bits + 16,
            UNZIP => window_bits + 32,
            DEFLATERAW | INFLATERAW => -window_bits,
            _ => window_bits,
        };
        ZlibContext {
            strm: z::z_stream {
                next_in: std::ptr::null_mut(),
                avail_in: 0,
                total_in: 0,
                next_out: std::ptr::null_mut(),
                avail_out: 0,
                total_out: 0,
                msg: std::ptr::null_mut(),
                state: std::ptr::null_mut(),
                zalloc,
                zfree,
                opaque: std::ptr::null_mut(),
                data_type: 0,
                adler: 0,
                reserved: 0,
            },
            initialized: false,
            err: z::Z_OK,
            mode,
            window_bits,
            level,
            mem_level,
            strategy,
            dictionary,
            gzip_id_bytes_read: 0,
            reject_garbage,
        }
    }

    fn compresses(&self) -> bool {
        matches!(self.mode, DEFLATE | GZIP | DEFLATERAW)
    }

    /// `InitializeZlib`: the stream is set up on first use.
    fn initialize(&mut self) -> Result<(), CodecError> {
        if self.initialized {
            return Ok(());
        }
        let size = std::mem::size_of::<z::z_stream>() as c_int;
        // SAFETY: `strm` holds valid allocators and lives in this box, so its
        // address is stable for the back pointer zlib keeps.
        self.err = unsafe {
            if self.compresses() {
                z::deflateInit2_(
                    &mut self.strm,
                    self.level,
                    z::Z_DEFLATED,
                    self.window_bits,
                    self.mem_level,
                    self.strategy,
                    z::zlibVersion(),
                    size,
                )
            } else {
                z::inflateInit2_(&mut self.strm, self.window_bits, z::zlibVersion(), size)
            }
        };
        if self.err != z::Z_OK {
            self.dictionary.clear();
            self.mode = NONE;
            return Err(self.error("Init error"));
        }
        self.initialized = true;
        self.set_dictionary()
    }

    fn set_dictionary(&mut self) -> Result<(), CodecError> {
        if self.dictionary.is_empty() {
            return Ok(());
        }
        let (dict, len) = (self.dictionary.as_ptr(), self.dictionary.len() as z::uInt);
        // SAFETY: the stream is initialized and `dict` outlives the call.
        self.err = unsafe {
            match self.mode {
                DEFLATE | DEFLATERAW => z::deflateSetDictionary(&mut self.strm, dict, len),
                // The other inflate modes ask for theirs with Z_NEED_DICT.
                INFLATERAW => z::inflateSetDictionary(&mut self.strm, dict, len),
                _ => z::Z_OK,
            }
        };
        if self.err != z::Z_OK {
            return Err(self.error("Failed to set dictionary"));
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), CodecError> {
        self.initialize()?;
        // SAFETY: the stream is initialized.
        self.err = unsafe {
            if self.compresses() {
                z::deflateReset(&mut self.strm)
            } else {
                z::inflateReset(&mut self.strm)
            }
        };
        if self.err != z::Z_OK {
            return Err(self.error("Failed to reset stream"));
        }
        self.set_dictionary()
    }

    fn set_params(&mut self, level: c_int, strategy: c_int) -> Result<(), CodecError> {
        self.initialize()?;
        if !matches!(self.mode, DEFLATE | DEFLATERAW) {
            return Ok(());
        }
        // `params()` runs right after a full flush, so nothing is pending; the
        // window only has to exist.
        let mut spare = [0u8; 64];
        self.strm.next_out = spare.as_mut_ptr();
        self.strm.avail_out = spare.len() as z::uInt;
        // SAFETY: the stream is initialized and `spare` outlives the call.
        self.err = unsafe { z::deflateParams(&mut self.strm, level, strategy) };
        self.release_windows();
        if self.err != z::Z_OK && self.err != z::Z_BUF_ERROR {
            return Err(self.error("Failed to set parameters"));
        }
        Ok(())
    }

    fn release_windows(&mut self) {
        self.strm.next_in = std::ptr::null_mut();
        self.strm.avail_in = 0;
        self.strm.next_out = std::ptr::null_mut();
        self.strm.avail_out = 0;
    }

    fn step(&mut self, flush: c_int, input: &[u8], out: &mut [u8]) -> Step {
        self.initialize()?;
        self.strm.next_in = input.as_ptr() as *mut u8;
        self.strm.avail_in = input.len() as z::uInt;
        self.strm.next_out = out.as_mut_ptr();
        self.strm.avail_out = out.len() as z::uInt;
        self.run(flush, input);
        let left = (self.strm.avail_out as usize, self.strm.avail_in as usize);
        let failure = self.failure(flush);
        self.release_windows();
        failure.map_or(Ok(left), Err)
    }

    /// `DoThreadPoolWork`.
    fn run(&mut self, flush: c_int, input: &[u8]) {
        if self.compresses() {
            // SAFETY: `step` set both windows.
            self.err = unsafe { z::deflate(&mut self.strm, flush) };
            return;
        }
        if self.mode == UNZIP {
            // Tell gzip from zlib by the magic, which may arrive split.
            for byte in input.iter().take(2 - self.gzip_id_bytes_read) {
                if *byte != GZIP_HEADER[self.gzip_id_bytes_read] {
                    self.mode = INFLATE;
                    break;
                }
                self.gzip_id_bytes_read += 1;
                if self.gzip_id_bytes_read == GZIP_HEADER.len() {
                    self.mode = GUNZIP;
                    break;
                }
            }
        }
        // SAFETY (all calls below): `step` set both windows and `dictionary`
        // outlives the call.
        self.err = unsafe { z::inflate(&mut self.strm, flush) };
        if self.mode != INFLATERAW && self.err == z::Z_NEED_DICT && !self.dictionary.is_empty() {
            let (dict, len) = (self.dictionary.as_ptr(), self.dictionary.len() as z::uInt);
            self.err = unsafe { z::inflateSetDictionary(&mut self.strm, dict, len) };
            if self.err == z::Z_OK {
                self.err = unsafe { z::inflate(&mut self.strm, flush) };
            } else if self.err == z::Z_DATA_ERROR {
                // Both calls report Z_DATA_ERROR; make a bad dictionary
                // distinguishable from bad input.
                self.err = z::Z_NEED_DICT;
            }
        }
        // Bytes after the end of a gzip member are another member, unless they
        // are the zero padding some archivers write.
        while self.strm.avail_in > 0
            && self.mode == GUNZIP
            && self.err == z::Z_STREAM_END
            && !self.reject_garbage
            // SAFETY: `avail_in` bytes remain at `next_in`.
            && unsafe { *self.strm.next_in } != 0
        {
            if self.reset().is_err() {
                return;
            }
            self.err = unsafe { z::inflate(&mut self.strm, flush) };
        }
    }

    /// `GetErrorInfo`.
    fn failure(&self, flush: c_int) -> Option<CodecError> {
        match self.err {
            z::Z_OK | z::Z_BUF_ERROR if self.strm.avail_out != 0 && flush == z::Z_FINISH => {
                Some(self.error("unexpected end of file"))
            }
            z::Z_OK | z::Z_BUF_ERROR | z::Z_STREAM_END => None,
            z::Z_NEED_DICT if self.dictionary.is_empty() => Some(self.error("Missing dictionary")),
            z::Z_NEED_DICT => Some(self.error("Bad dictionary")),
            _ => Some(self.error("Zlib error")),
        }
    }

    /// `ErrorForMessage`: zlib's own message wins.
    fn error(&self, message: &str) -> CodecError {
        let own = (!self.strm.msg.is_null()).then(|| {
            // SAFETY: zlib's messages are static NUL-terminated strings.
            unsafe { std::ffi::CStr::from_ptr(self.strm.msg) }
                .to_string_lossy()
                .into_owned()
        });
        let code = match self.err {
            z::Z_OK => "Z_OK",
            z::Z_STREAM_END => "Z_STREAM_END",
            z::Z_NEED_DICT => "Z_NEED_DICT",
            z::Z_ERRNO => "Z_ERRNO",
            z::Z_STREAM_ERROR => "Z_STREAM_ERROR",
            z::Z_DATA_ERROR => "Z_DATA_ERROR",
            z::Z_MEM_ERROR => "Z_MEM_ERROR",
            z::Z_BUF_ERROR => "Z_BUF_ERROR",
            z::Z_VERSION_ERROR => "Z_VERSION_ERROR",
            _ => "Z_UNKNOWN_ERROR",
        };
        CodecError::new(own.as_deref().unwrap_or(message), self.err, code)
    }
}

impl Drop for ZlibContext {
    fn drop(&mut self) {
        if !self.initialized {
            return;
        }
        // SAFETY: the stream is initialized and dropped once.
        unsafe {
            if self.compresses() {
                z::deflateEnd(&mut self.strm);
            } else {
                z::inflateEnd(&mut self.strm);
            }
        }
    }
}

// ── Brotli ───────────────────────────────────────────────────────────────────

use brotli::enc::backward_references::BrotliEncoderMode;
use brotli::enc::encode::{BrotliEncoderOperation, BrotliEncoderStateStruct};
use brotli::enc::StandardAlloc;
use brotli::BrotliResult as DecodeResult;

/// `BrotliEncoderContext`.
struct BrotliEncoder {
    params: Vec<(i32, u32)>,
    dictionary: Vec<u8>,
    state: Option<BrotliEncoderStateStruct<StandardAlloc>>,
}

const BROTLI_OPERATION_FINISH: i32 = 2;

impl BrotliEncoder {
    fn reset(&mut self) -> Result<(), CodecError> {
        let mut state = BrotliEncoderStateStruct::new(StandardAlloc::default());
        for (key, value) in &self.params {
            let (n, params) = (*value, &mut state.params);
            match key {
                0 => {
                    params.mode = match n {
                        1 => BrotliEncoderMode::BROTLI_MODE_TEXT,
                        2 => BrotliEncoderMode::BROTLI_MODE_FONT,
                        _ => BrotliEncoderMode::BROTLI_MODE_GENERIC,
                    }
                }
                1 => params.quality = n as i32,
                2 => params.lgwin = n as i32,
                3 => params.lgblock = n as i32,
                4 if n <= 1 => params.disable_literal_context_modeling = n as i32,
                5 => params.size_hint = n as usize,
                6 => params.large_window = n != 0,
                7 => params.dist.distance_postfix_bits = n,
                8 => params.dist.num_direct_distance_codes = n,
                _ => return Err(param_failed()),
            }
        }
        if !self.dictionary.is_empty() {
            state.set_custom_dictionary(self.dictionary.len(), &self.dictionary);
        }
        self.state = Some(state);
        Ok(())
    }

    fn step(&mut self, flush: i32, input: &[u8], out: &mut [u8]) -> Step {
        let op = match flush {
            0 => BrotliEncoderOperation::BROTLI_OPERATION_PROCESS,
            1 => BrotliEncoderOperation::BROTLI_OPERATION_FLUSH,
            BROTLI_OPERATION_FINISH => BrotliEncoderOperation::BROTLI_OPERATION_FINISH,
            _ => BrotliEncoderOperation::BROTLI_OPERATION_EMIT_METADATA,
        };
        let (mut avail_in, mut avail_out) = (input.len(), out.len());
        let ok = self.state.as_mut().is_some_and(|state| {
            state.compress_stream(
                op,
                &mut avail_in,
                input,
                &mut 0,
                &mut avail_out,
                out,
                &mut 0,
                &mut None,
                &mut |_, _, _, _| (),
            )
        });
        if ok {
            Ok((avail_out, avail_in))
        } else {
            Err(CodecError::new(
                "Compression failed",
                -1,
                "ERR_BROTLI_COMPRESSION_FAILED",
            ))
        }
    }
}

type BrotliDecoderState = brotli::BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>;

/// `BrotliDecoderContext`.
struct BrotliDecoder {
    dictionary: Vec<u8>,
    large_window: bool,
    state: Option<BrotliDecoderState>,
    last: DecodeResult,
}

impl BrotliDecoder {
    fn reset(&mut self) {
        let alloc = StandardAlloc::default;
        let mut state = if self.dictionary.is_empty() {
            BrotliDecoderState::new(alloc(), alloc(), alloc())
        } else {
            BrotliDecoderState::new_with_custom_dictionary(
                alloc(),
                alloc(),
                alloc(),
                self.dictionary.clone().into(),
            )
        };
        state.large_window = self.large_window;
        self.state = Some(state);
    }

    fn step(&mut self, flush: i32, input: &[u8], out: &mut [u8]) -> Step {
        let Some(state) = self.state.as_mut() else {
            return Ok((out.len(), input.len()));
        };
        let (mut avail_in, mut avail_out) = (input.len(), out.len());
        self.last = brotli::BrotliDecompressStream(
            &mut avail_in,
            &mut 0,
            input,
            &mut avail_out,
            &mut 0,
            out,
            &mut 0,
            state,
        );
        match self.last {
            DecodeResult::ResultFailure => {
                // `"ERR_"` in front of `BrotliDecoderErrorString`, whose names
                // start with an underscore.
                let name = format!("{:?}", state.error_code);
                let name = name.trim_start_matches("BROTLI_DECODER");
                Err(CodecError::new(
                    "Decompression failed",
                    state.error_code as i32,
                    &format!("ERR_{name}"),
                ))
            }
            DecodeResult::NeedsMoreInput if flush == BROTLI_OPERATION_FINISH => {
                Err(CodecError::unexpected_end())
            }
            _ => Ok((avail_out, avail_in)),
        }
    }
}

// ── Zstd ─────────────────────────────────────────────────────────────────────

use zstd::zstd_safe::{self, zstd_sys};

// The parameter is a C enum that node fills from user input; the bindings'
// Rust enum has no value for most integers.
extern "C" {
    fn ZSTD_CCtx_setParameter(ctx: *mut c_void, param: c_int, value: c_int) -> usize;
    fn ZSTD_DCtx_setParameter(ctx: *mut c_void, param: c_int, value: c_int) -> usize;
}

fn zstd_failed(rc: usize) -> bool {
    // SAFETY: a pure function of its argument.
    unsafe { zstd_sys::ZSTD_isError(rc) != 0 }
}

/// `ZSTD_getErrorCode` with node's `ZstdStrerror` name for it.
fn zstd_error(rc: usize) -> CodecError {
    let errno = rc.wrapping_neg() as i32;
    let name = match errno {
        10 => "prefix_unknown",
        12 => "version_unsupported",
        14 => "frameParameter_unsupported",
        16 => "frameParameter_windowTooLarge",
        20 => "corruption_detected",
        22 => "checksum_wrong",
        24 => "literals_headerWrong",
        30 => "dictionary_corrupted",
        32 => "dictionary_wrong",
        34 => "dictionaryCreation_failed",
        40 => "parameter_unsupported",
        41 => "parameter_combination_unsupported",
        42 => "parameter_outOfBound",
        44 => "tableLog_tooLarge",
        46 => "maxSymbolValue_tooLarge",
        48 => "maxSymbolValue_tooSmall",
        50 => "stabilityCondition_notRespected",
        60 => "stage_wrong",
        62 => "init_missing",
        64 => "memory_allocation",
        66 => "workSpace_tooSmall",
        70 => "dstSize_tooSmall",
        72 => "srcSize_wrong",
        74 => "dstBuffer_null",
        80 => "noForwardProgress_destFull",
        82 => "noForwardProgress_inputEmpty",
        _ => "GENERIC",
    };
    CodecError::new(
        zstd_safe::get_error_name(rc),
        errno,
        &format!("ZSTD_error_{name}"),
    )
}

/// `ZstdCompressContext`.
struct ZstdEncoder {
    ctx: *mut zstd_sys::ZSTD_CCtx,
    pledged: Option<u64>,
}

impl Drop for ZstdEncoder {
    fn drop(&mut self) {
        // SAFETY: created in `open`, freed once.
        unsafe { zstd_sys::ZSTD_freeCCtx(self.ctx) };
    }
}

impl ZstdEncoder {
    /// Start a session: `ZSTD_CCtx_reset` and the pledged size.
    fn reset(&mut self) -> Result<(), CodecError> {
        use zstd_sys::ZSTD_ResetDirective::ZSTD_reset_session_only;
        let pledged = self
            .pledged
            .unwrap_or(zstd_sys::ZSTD_CONTENTSIZE_UNKNOWN as u64);
        // SAFETY: `ctx` is live.
        let rc = unsafe {
            zstd_sys::ZSTD_CCtx_reset(self.ctx, ZSTD_reset_session_only);
            zstd_sys::ZSTD_CCtx_setPledgedSrcSize(self.ctx, pledged)
        };
        if zstd_failed(rc) {
            return Err(CodecError::new(
                "Could not set pledged src size",
                -1,
                "ERR_ZLIB_INITIALIZATION_FAILED",
            ));
        }
        Ok(())
    }

    fn step(&mut self, flush: i32, input: &[u8], out: &mut [u8]) -> Step {
        use zstd_sys::ZSTD_EndDirective::*;
        let end = match flush {
            0 => ZSTD_e_continue,
            1 => ZSTD_e_flush,
            _ => ZSTD_e_end,
        };
        let (mut source, mut sink) = zstd_windows(input, out);
        // SAFETY: `ctx` is live and both windows outlive the call.
        let rc = unsafe { zstd_sys::ZSTD_compressStream2(self.ctx, &mut sink, &mut source, end) };
        if zstd_failed(rc) {
            return Err(zstd_error(rc));
        }
        Ok((sink.size - sink.pos, source.size - source.pos))
    }
}

fn zstd_windows(
    input: &[u8],
    out: &mut [u8],
) -> (zstd_sys::ZSTD_inBuffer, zstd_sys::ZSTD_outBuffer) {
    (
        zstd_sys::ZSTD_inBuffer {
            src: input.as_ptr().cast(),
            size: input.len(),
            pos: 0,
        },
        zstd_sys::ZSTD_outBuffer {
            dst: out.as_mut_ptr().cast(),
            size: out.len(),
            pos: 0,
        },
    )
}

/// `ZstdDecompressContext`.
struct ZstdDecoder {
    ctx: *mut zstd_sys::ZSTD_DCtx,
    /// The last frame ended and no other has begun.
    frame_done: bool,
    /// Bytes after a frame that could still turn out to be the next one's magic.
    pending: Vec<u8>,
}

impl Drop for ZstdDecoder {
    fn drop(&mut self) {
        // SAFETY: created in `open`, freed once.
        unsafe { zstd_sys::ZSTD_freeDCtx(self.ctx) };
    }
}

const ZSTD_E_END: i32 = 2;

impl ZstdDecoder {
    fn reset(&mut self) {
        use zstd_sys::ZSTD_ResetDirective::ZSTD_reset_session_only;
        // SAFETY: `ctx` is live.
        unsafe { zstd_sys::ZSTD_DCtx_reset(self.ctx, ZSTD_reset_session_only) };
        self.frame_done = false;
        self.pending.clear();
    }

    fn step(&mut self, flush: i32, input: &[u8], out: &mut [u8]) -> Step {
        let held = std::mem::take(&mut self.pending);
        let joined = [held.as_slice(), input].concat();
        let (mut source, mut sink) = zstd_windows(&joined, out);
        while !self.frame_done || starts_frame(&joined[source.pos..]) {
            // SAFETY: `ctx` is live and both windows outlive the call.
            let rc = unsafe { zstd_sys::ZSTD_decompressStream(self.ctx, &mut sink, &mut source) };
            if zstd_failed(rc) {
                return Err(zstd_error(rc));
            }
            self.frame_done = rc == 0;
            if !self.frame_done || sink.pos == sink.size {
                break;
            }
        }
        if flush == ZSTD_E_END && !self.frame_done && sink.pos < sink.size {
            return Err(CodecError::unexpected_end());
        }
        // Whatever follows a complete frame without opening another is left
        // unread, for `rejectGarbageAfterEnd` to judge, unless the next write
        // could complete a magic number.
        let rest = &joined[source.pos..];
        if flush != ZSTD_E_END && self.frame_done && begins_magic(rest) {
            self.pending = rest.to_vec();
            return Ok((sink.size - sink.pos, 0));
        }
        Ok((sink.size - sink.pos, rest.len()))
    }
}

/// Whether `bytes` are a proper prefix of a zstd or skippable frame's magic.
fn begins_magic(bytes: &[u8]) -> bool {
    let zstd = zstd_sys::ZSTD_MAGICNUMBER.to_le_bytes();
    let prefix = |magic: &[u8; 4]| magic.starts_with(bytes);
    (1..4).contains(&bytes.len())
        && (prefix(&zstd) || (0x50..=0x5f).any(|low| prefix(&[low, 0x2a, 0x4d, 0x18])))
}

/// Whether `bytes` open a zstd frame or a skippable one.
fn starts_frame(bytes: &[u8]) -> bool {
    bytes.first_chunk::<4>().is_some_and(|magic| {
        let magic = u32::from_le_bytes(*magic);
        magic == zstd_sys::ZSTD_MAGICNUMBER || magic & 0xffff_fff0 == 0x184d_2a50
    })
}
