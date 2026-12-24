//! `internalBinding('crypto')`'s `Hash`, `Hmac` and `CipherBase` handles.
//!
//! The classes a script sees are JavaScript (`nodelib/internal/crypto/{hash,cipher}.js`,
//! node's own); these are the contexts behind them,
//! each fed incrementally: a digest runs over what it is given as it arrives,
//! and a cipher returns the blocks that are complete.

use crate::host::{coded_error, with_host};
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, KeyIvInit, StreamCipher, StreamCipherSeek};
use fusevm::Value;
use ghash::universal_hash::UniversalHash;
use sha2::digest::{DynDigest, ExtendableOutput, Update, XofReader};
use std::cell::RefCell;

use super::crypto::{update_bytes, val_bytes_at};
use super::{arg_num, arg_str};

/// The functions of the `crypto_handle` binding.
pub const BINDING: &[&str] = &[
    "hashOpen",
    "hmacOpen",
    "update",
    "copy",
    "digest",
    "cipherOpen",
    "cipherUpdate",
    "cipherFinal",
    "setAutoPadding",
    "setAAD",
    "setAuthTag",
    "setLength",
    "cipherInfo",
];

enum Handle {
    Hash(Box<HashState>),
    Hmac(Box<HmacState>),
    Cipher(Box<Cipher>),
}

thread_local! {
    static HANDLES: RefCell<Vec<Option<Handle>>> = const { RefCell::new(Vec::new()) };
}

fn open(handle: Handle) -> Value {
    HANDLES.with(|c| {
        let mut handles = c.borrow_mut();
        let id = handles
            .iter()
            .position(Option::is_none)
            .unwrap_or(handles.len());
        if id == handles.len() {
            handles.push(None);
        }
        handles[id] = Some(handle);
        Value::Float(id as f64)
    })
}

fn with_handle<T>(id: usize, f: impl FnOnce(&mut Handle) -> T) -> Option<T> {
    HANDLES.with(|c| c.borrow_mut().get_mut(id).and_then(Option::as_mut).map(f))
}

pub fn call(method: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let id = arg_num(args, 0) as usize;
    let cipher = |f: &dyn Fn(&mut Cipher) -> Result<Value, String>| {
        with_handle(id, |h| match h {
            Handle::Cipher(c) => f(c),
            _ => Err(invalid_state()),
        })
        .unwrap_or_else(|| Err(invalid_state()))
    };
    Some(match method {
        // (algorithm[, outputLength]) → id
        "hashOpen" => {
            let length = args
                .get(1)
                .filter(|v| !with_host(|h| h.is_nullish(v)))
                .map(|v| with_host(|h| h.to_number(v)) as usize);
            HashState::new(&arg_str(args, 0))
                .ok_or_else(|| "Error: Digest method not supported".to_string())
                .and_then(|state| state.with_output_length(length))
                .map(|state| open(Handle::Hash(Box::new(state))))
        }
        // (algorithm, key) → id
        "hmacOpen" => {
            let name = arg_str(args, 0);
            hmac(&name, &val_bytes_at(args, 1))
                .ok_or_else(|| {
                    coded_error(
                        "TypeError",
                        "ERR_CRYPTO_INVALID_DIGEST",
                        &format!("Invalid digest: {name}"),
                    )
                })
                .map(open)
        }
        // (id, data, encoding)
        "update" => data_bytes(args).map(|bytes| {
            with_handle(id, |h| match h {
                Handle::Hash(state) => state.update(&bytes),
                Handle::Hmac(hmac) => hmac.inner.update(&bytes),
                Handle::Cipher(_) => {}
            });
            Value::Undef
        }),
        "copy" => Ok(with_handle(id, |h| match h {
            Handle::Hash(state) => Some(Handle::Hash(state.clone())),
            _ => None,
        })
        .flatten()
        .map_or(Value::Undef, open)),
        // Finishes and releases the handle.
        "digest" => {
            let handle = HANDLES.with(|c| c.borrow_mut().get_mut(id).and_then(Option::take));
            let out = match handle {
                Some(Handle::Hash(state)) => state.finish(),
                Some(Handle::Hmac(hmac)) => {
                    let HmacState { inner, mut outer } = *hmac;
                    outer.update(&inner.finish());
                    outer.finish()
                }
                _ => Vec::new(),
            };
            Ok(super::buffer::pooled(&out))
        }
        // (name, encrypt, key, iv, authTagLength) → id
        "cipherOpen" => Cipher::open(args).map(|c| open(Handle::Cipher(Box::new(c)))),
        "cipherUpdate" => data_bytes(args).and_then(|bytes| {
            cipher(&|c| c.update(&bytes).map(|out| super::buffer::from_bytes(&out)))
        }),
        // → [output, tag or undefined]; releases the handle.
        "cipherFinal" => {
            let handle = HANDLES.with(|c| c.borrow_mut().get_mut(id).and_then(Option::take));
            match handle {
                Some(Handle::Cipher(mut c)) => c.finish().map(|out| {
                    let out = super::buffer::from_bytes(&out);
                    let tag = match &c.tag {
                        Some(tag) if c.encrypt => super::buffer::from_bytes(tag),
                        _ => Value::Undef,
                    };
                    with_host(|h| h.new_array(vec![out, tag]))
                }),
                _ => Err(invalid_state()),
            }
        }
        "setLength" => {
            let length = arg_num(args, 1) as usize;
            with_handle(id, |h| match h {
                Handle::Hash(state) => state
                    .clone()
                    .with_output_length(Some(length))
                    .map(|s| **state = s),
                _ => Ok(()),
            })
            .unwrap_or(Ok(()))
            .map(|()| Value::Undef)
        }
        "cipherInfo" => Ok(cipher_info(args)),
        "setAutoPadding" => {
            let on = with_host(|h| h.truthy(args.get(1).unwrap_or(&Value::Undef)));
            cipher(&|c| {
                c.padding = on;
                Ok(Value::Undef)
            })
        }
        "setAAD" => {
            let aad = val_bytes_at(args, 1);
            cipher(&|c| Ok(Value::Bool(c.set_aad(&aad))))
        }
        "setAuthTag" => {
            let tag = val_bytes_at(args, 1);
            cipher(&|c| c.set_tag(&tag).map(Value::Bool))
        }
        _ => return None,
    })
}

/// The `data` and `encoding` after a handle id.
fn data_bytes(args: &[Value]) -> Result<Vec<u8>, String> {
    let enc = match args.get(2) {
        Some(v) if !with_host(|h| h.is_nullish(v)) => arg_str(args, 2),
        _ => "utf8".into(),
    };
    update_bytes(args.get(1..).unwrap_or_default(), &enc)
}

fn invalid_state() -> String {
    coded_error("Error", "ERR_CRYPTO_INVALID_STATE", "Invalid state")
}

// ── digests ──────────────────────────────────────────────────────────────────

/// `getHashes()`: the names node lists for the digests implemented here.
pub const HASHES: &[&str] = &[
    "RSA-MD5",
    "RSA-RIPEMD160",
    "RSA-SHA1",
    "RSA-SHA224",
    "RSA-SHA256",
    "RSA-SHA3-224",
    "RSA-SHA3-256",
    "RSA-SHA3-384",
    "RSA-SHA3-512",
    "RSA-SHA384",
    "RSA-SHA512",
    "RSA-SHA512/224",
    "RSA-SHA512/256",
    "blake2b-512",
    "blake2b512",
    "blake2s-256",
    "blake2s256",
    "md5",
    "ripemd",
    "ripemd-160",
    "ripemd160",
    "rmd160",
    "sha-1",
    "sha-224",
    "sha-256",
    "sha-384",
    "sha-512",
    "sha-512/224",
    "sha-512/256",
    "sha1",
    "sha2-224",
    "sha2-256",
    "sha2-384",
    "sha2-512",
    "sha2-512/224",
    "sha2-512/256",
    "sha224",
    "sha256",
    "sha3-224",
    "sha3-256",
    "sha3-384",
    "sha3-512",
    "sha384",
    "sha512",
    "sha512-224",
    "sha512-256",
    "shake-128",
    "shake-256",
    "shake128",
    "shake256",
];

/// A running digest.
#[derive(Clone)]
pub struct HashState {
    kind: Digest,
    /// The compression function's block, which HMAC pads its key to.
    block: usize,
    /// `options.outputLength`, for the extendable-output functions.
    length: usize,
}

/// An HMAC in progress: the outer digest waits for the inner one's result.
struct HmacState {
    inner: HashState,
    outer: HashState,
}

#[derive(Clone)]
enum Digest {
    Fixed(Box<dyn DynDigest>),
    Shake128(sha3::Shake128),
    Shake256(sha3::Shake256),
}

impl HashState {
    /// The digest OpenSSL fetches for `name`, case-insensitively and by any of
    /// its aliases.
    pub fn new(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let name = name.strip_prefix("rsa-").unwrap_or(&name);
        let fixed = |digest: Box<dyn DynDigest>, block| (Digest::Fixed(digest), block);
        let (kind, block) = match name {
            "md5" => fixed(Box::<md5::Md5>::default(), 64),
            "sha1" | "sha-1" => fixed(Box::<sha1::Sha1>::default(), 64),
            "sha224" | "sha-224" | "sha2-224" => fixed(Box::<sha2::Sha224>::default(), 64),
            "sha256" | "sha-256" | "sha2-256" => fixed(Box::<sha2::Sha256>::default(), 64),
            "sha384" | "sha-384" | "sha2-384" => fixed(Box::<sha2::Sha384>::default(), 128),
            "sha512" | "sha-512" | "sha2-512" => fixed(Box::<sha2::Sha512>::default(), 128),
            "sha512-224" | "sha512/224" | "sha-512/224" | "sha2-512/224" => {
                fixed(Box::<sha2::Sha512_224>::default(), 128)
            }
            "sha512-256" | "sha512/256" | "sha-512/256" | "sha2-512/256" => {
                fixed(Box::<sha2::Sha512_256>::default(), 128)
            }
            "sha3-224" => fixed(Box::<sha3::Sha3_224>::default(), 144),
            "sha3-256" => fixed(Box::<sha3::Sha3_256>::default(), 136),
            "sha3-384" => fixed(Box::<sha3::Sha3_384>::default(), 104),
            "sha3-512" => fixed(Box::<sha3::Sha3_512>::default(), 72),
            "ripemd160" | "ripemd-160" | "ripemd" | "rmd160" => {
                fixed(Box::<ripemd::Ripemd160>::default(), 64)
            }
            "blake2b512" | "blake2b-512" => fixed(Box::<blake2::Blake2b512>::default(), 128),
            "blake2s256" | "blake2s-256" => fixed(Box::<blake2::Blake2s256>::default(), 64),
            "shake128" | "shake-128" => (Digest::Shake128(Default::default()), 168),
            "shake256" | "shake-256" => (Digest::Shake256(Default::default()), 136),
            _ => return None,
        };
        let length = match &kind {
            Digest::Fixed(d) => d.output_size(),
            Digest::Shake128(_) => 16,
            Digest::Shake256(_) => 32,
        };
        Some(HashState {
            kind,
            block,
            length,
        })
    }

    fn with_output_length(mut self, length: Option<usize>) -> Result<Self, String> {
        match length {
            Some(n) if n != self.length && matches!(self.kind, Digest::Fixed(_)) => {
                Err(coded_error(
                    "Error",
                    "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH",
                    "error:030000B2:digital envelope routines::not XOF or invalid length",
                ))
            }
            Some(n) => {
                self.length = n;
                Ok(self)
            }
            None => Ok(self),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        match &mut self.kind {
            Digest::Fixed(d) => d.update(data),
            Digest::Shake128(d) => d.update(data),
            Digest::Shake256(d) => d.update(data),
        }
    }

    pub fn finish(self) -> Vec<u8> {
        let mut out = vec![0; self.length];
        match self.kind {
            Digest::Fixed(d) => return d.finalize().into_vec(),
            Digest::Shake128(d) => d.finalize_xof().read(&mut out),
            Digest::Shake256(d) => d.finalize_xof().read(&mut out),
        }
        out
    }
}

/// RFC 2104 over any fixed-output digest.
fn hmac(name: &str, key: &[u8]) -> Option<Handle> {
    let state = HashState::new(name).filter(|s| matches!(s.kind, Digest::Fixed(_)))?;
    let mut pad = if key.len() > state.block {
        let mut hashed = state.clone();
        hashed.update(key);
        hashed.finish()
    } else {
        key.to_vec()
    };
    pad.resize(state.block, 0);
    let (mut inner, mut outer) = (state.clone(), state);
    inner.update(&pad.iter().map(|b| b ^ 0x36).collect::<Vec<_>>());
    outer.update(&pad.iter().map(|b| b ^ 0x5c).collect::<Vec<_>>());
    Some(Handle::Hmac(Box::new(HmacState { inner, outer })))
}

// ── ciphers ──────────────────────────────────────────────────────────────────

/// `(name, nid, key length, IV length, block size)` as `getCipherInfo` reports
/// them; `getCiphers()` lists the names.
pub const CIPHERS: &[(&str, u32, usize, usize, usize)] = &[
    ("aes-128-cbc", 419, 16, 16, 16),
    ("aes-128-ctr", 904, 16, 16, 1),
    ("aes-128-ecb", 418, 16, 0, 16),
    ("aes-128-gcm", 895, 16, 12, 1),
    ("aes-192-cbc", 423, 24, 16, 16),
    ("aes-192-ctr", 905, 24, 16, 1),
    ("aes-192-ecb", 422, 24, 0, 16),
    ("aes-192-gcm", 898, 24, 12, 1),
    ("aes-256-cbc", 427, 32, 16, 16),
    ("aes-256-ctr", 906, 32, 16, 1),
    ("aes-256-ecb", 426, 32, 0, 16),
    ("aes-256-gcm", 901, 32, 12, 1),
    ("aes128", 419, 16, 16, 16),
    ("aes192", 423, 24, 16, 16),
    ("aes256", 427, 32, 16, 16),
    ("chacha20-poly1305", 1018, 32, 12, 1),
    ("id-aes128-gcm", 895, 16, 12, 1),
    ("id-aes192-gcm", 898, 24, 12, 1),
    ("id-aes256-gcm", 901, 32, 12, 1),
];

/// The row of [`CIPHERS`] for `name`, under any case.
pub fn cipher_row(name: &str) -> Option<&'static (&'static str, u32, usize, usize, usize)> {
    CIPHERS.iter().find(|row| row.0.eq_ignore_ascii_case(name))
}

/// `getCipherInfo(nameOrNid[, keyLength[, ivLength]])`, or `undefined` for a
/// cipher or a length it does not have.
fn cipher_info(args: &[Value]) -> Value {
    let wanted = args.first().unwrap_or(&Value::Undef);
    let row = match with_host(|h| h.as_str(wanted).map(|s| s.to_string())) {
        Some(name) => cipher_row(&name),
        None => {
            let nid = arg_num(args, 0);
            CIPHERS.iter().find(|row| row.1 as f64 == nid)
        }
    };
    let Some((name, nid, key_len, iv_len, block)) = row else {
        return Value::Undef;
    };
    let given = |i: usize| Some(arg_num(args, i)).filter(|n| !n.is_nan());
    let mut iv_len = *iv_len as f64;
    if given(1).is_some_and(|n| n != *key_len as f64) {
        return Value::Undef;
    }
    if let Some(n) = given(2) {
        // Only GCM and ChaCha20-Poly1305 take another length.
        let fits = match *name {
            n_ if n_.ends_with("gcm") => n > 0.0,
            "chacha20-poly1305" => (1.0..=12.0).contains(&n),
            _ => n == iv_len,
        };
        if !fits {
            return Value::Undef;
        }
        iv_len = n;
    }
    // The name OpenSSL knows the cipher by, whatever alias asked for it.
    let name = match *name {
        "aes128" => "aes-128-cbc",
        "aes192" => "aes-192-cbc",
        "aes256" => "aes-256-cbc",
        "aes-128-gcm" => "id-aes128-gcm",
        "aes-192-gcm" => "id-aes192-gcm",
        "aes-256-gcm" => "id-aes256-gcm",
        other => other,
    };
    let mode = match name {
        "chacha20-poly1305" => "stream",
        other => &other[other.len() - 3..],
    };
    with_host(|h| {
        let mut m = indexmap::IndexMap::new();
        m.insert("mode".into(), h.new_str(mode));
        m.insert("name".into(), h.new_str(name));
        m.insert("nid".into(), Value::Float(*nid as f64));
        m.insert("keyLength".into(), Value::Float(*key_len as f64));
        if mode != "stream" {
            m.insert("blockSize".into(), Value::Float(*block as f64));
        }
        if iv_len > 0.0 {
            m.insert("ivLength".into(), Value::Float(iv_len));
        }
        {
            let info = h.new_object(m);
            let null = h.null();
            h.set_proto(&info, null);
            info
        }
    })
}

type Block = [u8; 16];

enum Aes {
    Aes128(Box<aes::Aes128>),
    Aes192(Box<aes::Aes192>),
    Aes256(Box<aes::Aes256>),
}

impl Aes {
    fn new(key: &[u8]) -> Option<Self> {
        Some(match key.len() {
            16 => Aes::Aes128(Box::new(aes::Aes128::new_from_slice(key).ok()?)),
            24 => Aes::Aes192(Box::new(aes::Aes192::new_from_slice(key).ok()?)),
            _ => Aes::Aes256(Box::new(aes::Aes256::new_from_slice(key).ok()?)),
        })
    }

    fn encrypt(&self, block: &Block) -> Block {
        let mut b = GenericArray::from(*block);
        match self {
            Aes::Aes128(c) => c.encrypt_block(&mut b),
            Aes::Aes192(c) => c.encrypt_block(&mut b),
            Aes::Aes256(c) => c.encrypt_block(&mut b),
        }
        b.into()
    }

    fn decrypt(&self, block: &Block) -> Block {
        let mut b = GenericArray::from(*block);
        match self {
            Aes::Aes128(c) => c.decrypt_block(&mut b),
            Aes::Aes192(c) => c.decrypt_block(&mut b),
            Aes::Aes256(c) => c.decrypt_block(&mut b),
        }
        b.into()
    }
}

fn xor(a: &Block, b: &[u8]) -> Block {
    std::array::from_fn(|i| a[i] ^ b[i])
}

/// The key stream of CTR and GCM: `E(counter)`, `E(counter + 1)`, …
struct CounterStream {
    aes: Aes,
    counter: Block,
    /// How many low-order bytes of the counter count: all 16 in CTR, 4 in GCM.
    width: usize,
    stream: Block,
    used: usize,
}

impl CounterStream {
    fn new(aes: Aes, counter: Block, width: usize) -> Self {
        CounterStream {
            aes,
            counter,
            width,
            stream: [0; 16],
            used: 16,
        }
    }

    fn increment(&mut self) {
        for byte in self.counter[16 - self.width..].iter_mut().rev() {
            *byte = byte.wrapping_add(1);
            if *byte != 0 {
                break;
            }
        }
    }

    fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            if self.used == 16 {
                self.stream = self.aes.encrypt(&self.counter);
                self.increment();
                self.used = 0;
            }
            *byte ^= self.stream[self.used];
            self.used += 1;
        }
    }
}

/// The polynomial MAC of an AEAD mode, over the padded AAD, the padded
/// ciphertext and their lengths.
struct Mac {
    hash: Polynomial,
    pending: Vec<u8>,
    aad_len: u64,
    text_len: u64,
    text_begun: bool,
}

enum Polynomial {
    Ghash(ghash::GHash),
    Poly1305(Box<poly1305::Poly1305>),
}

impl Mac {
    fn new(hash: Polynomial) -> Self {
        Mac {
            hash,
            pending: Vec::new(),
            aad_len: 0,
            text_len: 0,
            text_begun: false,
        }
    }

    fn absorb(&mut self, bytes: &[u8]) {
        match &mut self.hash {
            Polynomial::Ghash(h) => h.update_padded(bytes),
            Polynomial::Poly1305(h) => h.update_padded(bytes),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let whole = self.pending.len() / 16 * 16;
        let rest = self.pending.split_off(whole);
        let blocks = std::mem::replace(&mut self.pending, rest);
        self.absorb(&blocks);
    }

    fn pad(&mut self) {
        let rest = std::mem::take(&mut self.pending);
        self.absorb(&rest);
    }

    fn aad(&mut self, bytes: &[u8]) {
        self.aad_len += bytes.len() as u64;
        self.write(bytes);
    }

    fn text(&mut self, ciphertext: &[u8]) {
        if !self.text_begun {
            self.text_begun = true;
            self.pad();
        }
        self.text_len += ciphertext.len() as u64;
        self.write(ciphertext);
    }

    fn finish(mut self) -> Block {
        self.pad();
        let lengths = match self.hash {
            Polynomial::Ghash(_) => [
                (self.aad_len * 8).to_be_bytes(),
                (self.text_len * 8).to_be_bytes(),
            ],
            Polynomial::Poly1305(_) => [self.aad_len.to_le_bytes(), self.text_len.to_le_bytes()],
        };
        self.absorb(&lengths.concat());
        match self.hash {
            Polynomial::Ghash(h) => h.finalize().into(),
            Polynomial::Poly1305(h) => h.finalize().into(),
        }
    }
}

enum Mode {
    Ecb(Aes),
    Cbc(Aes, Block),
    Ctr(CounterStream),
    /// The stream, its MAC (taken at the end) and `E(J0)`.
    Gcm(CounterStream, Option<Mac>, Block),
    ChaCha(Box<chacha20::ChaCha20>, Option<Mac>),
}

/// `CipherBase`.
struct Cipher {
    mode: Mode,
    encrypt: bool,
    padding: bool,
    /// Input short of a block (or, decrypting, a last block that may be padding).
    held: Vec<u8>,
    tag: Option<Vec<u8>>,
    tag_len: Option<usize>,
}

impl Cipher {
    fn open(args: &[Value]) -> Result<Self, String> {
        let encrypt = with_host(|h| h.truthy(args.get(1).unwrap_or(&Value::Undef)));
        let iv_arg = args.get(3).unwrap_or(&Value::Undef);
        let no_iv = with_host(|h| h.is_null(iv_arg));
        let Some((name, _, key_len, iv_len, _)) = cipher_row(&arg_str(args, 0)) else {
            return Err(coded_error(
                "Error",
                "ERR_CRYPTO_UNKNOWN_CIPHER",
                "Unknown cipher",
            ));
        };
        let key = val_bytes_at(args, 2);
        let iv = if no_iv {
            Vec::new()
        } else {
            val_bytes_at(args, 3)
        };
        let gcm = name.ends_with("gcm");
        if key.len() != *key_len {
            return Err(coded_error(
                "RangeError",
                "ERR_CRYPTO_INVALID_KEYLEN",
                "Invalid key length",
            ));
        }
        // GCM derives its counter from an IV of any length but zero.
        if if gcm {
            iv.is_empty()
        } else {
            iv.len() != *iv_len
        } {
            return Err(coded_error(
                "TypeError",
                "ERR_CRYPTO_INVALID_IV",
                "Invalid initialization vector",
            ));
        }
        let tag_len = Some(arg_num(args, 4))
            .filter(|n| *n >= 0.0)
            .map(|n| n as usize);
        if let Some(n) = tag_len.filter(|n| gcm && !gcm_tag_len(*n)) {
            return Err(bad_tag_len(n));
        }
        let aes = || Aes::new(&key).ok_or_else(invalid_state);
        let iv_block = || -> Block { std::array::from_fn(|i| iv[i]) };
        let mode = if gcm {
            gcm_mode(aes()?, &iv)
        } else if name.starts_with("chacha20") {
            chacha_mode(&key, &iv)
        } else if name.ends_with("ecb") {
            Mode::Ecb(aes()?)
        } else if name.ends_with("ctr") {
            Mode::Ctr(CounterStream::new(aes()?, iv_block(), 16))
        } else {
            Mode::Cbc(aes()?, iv_block())
        };
        Ok(Cipher {
            mode,
            encrypt,
            padding: true,
            held: Vec::new(),
            tag: None,
            tag_len,
        })
    }

    fn update(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
        let encrypt = self.encrypt;
        let mut out = data.to_vec();
        let mut authenticated = |mac: &mut Option<Mac>, apply: &mut dyn FnMut(&mut [u8])| {
            if !encrypt {
                if let Some(mac) = mac {
                    mac.text(&out);
                }
            }
            apply(&mut out);
            if encrypt {
                if let Some(mac) = mac {
                    mac.text(&out);
                }
            }
        };
        match &mut self.mode {
            Mode::Ctr(stream) => stream.apply(&mut out),
            Mode::Gcm(stream, mac, _) => authenticated(mac, &mut |d| stream.apply(d)),
            Mode::ChaCha(stream, mac) => authenticated(mac, &mut |d| stream.apply_keystream(d)),
            Mode::Ecb(_) | Mode::Cbc(..) => {
                self.held.extend_from_slice(data);
                let mut whole = self.held.len() / 16;
                // The last block of a padded message is not known to be the
                // last until `final`.
                if !encrypt && self.padding && whole > 0 && self.held.len() % 16 == 0 {
                    whole -= 1;
                }
                let rest = self.held.split_off(whole * 16);
                let input = std::mem::replace(&mut self.held, rest);
                return Ok(self.blocks(&input));
            }
        }
        Ok(out)
    }

    /// Run whole blocks through ECB or CBC.
    fn blocks(&mut self, input: &[u8]) -> Vec<u8> {
        let encrypt = self.encrypt;
        input
            .chunks_exact(16)
            .flat_map(|chunk| {
                let block: Block = std::array::from_fn(|i| chunk[i]);
                match &mut self.mode {
                    Mode::Cbc(aes, chain) if encrypt => {
                        *chain = aes.encrypt(&xor(chain, chunk));
                        *chain
                    }
                    Mode::Cbc(aes, chain) => {
                        let plain = xor(chain, &aes.decrypt(&block));
                        *chain = block;
                        plain
                    }
                    Mode::Ecb(aes) if encrypt => aes.encrypt(&block),
                    Mode::Ecb(aes) => aes.decrypt(&block),
                    _ => block,
                }
            })
            .collect()
    }

    fn finish(&mut self) -> Result<Vec<u8>, String> {
        match &mut self.mode {
            Mode::Ctr(_) => Ok(Vec::new()),
            Mode::Gcm(_, mac, mask) => {
                let tag = mac.take().map(|m| xor(mask, &m.finish()));
                self.settle_tag(tag)
            }
            Mode::ChaCha(_, mac) => {
                let tag = mac.take().map(Mac::finish);
                self.settle_tag(tag)
            }
            Mode::Ecb(_) | Mode::Cbc(..) => self.finish_blocks(),
        }
    }

    /// Publish the computed tag, or check it against the expected one.
    fn settle_tag(&mut self, computed: Option<Block>) -> Result<Vec<u8>, String> {
        let computed = computed.unwrap_or_default();
        if self.encrypt {
            self.tag = Some(computed[..self.tag_len.unwrap_or(16).min(16)].to_vec());
            return Ok(Vec::new());
        }
        let Some(expected) = &self.tag else {
            return Err(coded_error(
                "Error",
                "ERR_OSSL_TAG_NOT_SET",
                "error:1C800077:Provider routines::tag not set",
            ));
        };
        use subtle::ConstantTimeEq;
        if bool::from(computed[..expected.len()].ct_eq(expected)) {
            Ok(Vec::new())
        } else {
            Err(bad_decrypt())
        }
    }

    fn finish_blocks(&mut self) -> Result<Vec<u8>, String> {
        let mut last = std::mem::take(&mut self.held);
        let wrong_length = || {
            coded_error(
                "Error",
                "ERR_OSSL_WRONG_FINAL_BLOCK_LENGTH",
                "error:1C80006B:Provider routines::wrong final block length",
            )
        };
        if !self.padding {
            return if last.is_empty() {
                Ok(last)
            } else {
                Err(wrong_length())
            };
        }
        // PKCS#7.
        if self.encrypt {
            let n = 16 - last.len();
            last.resize(16, n as u8);
            return Ok(self.blocks(&last));
        }
        if last.len() != 16 {
            return Err(wrong_length());
        }
        let mut plain = self.blocks(&last);
        let n = plain[15] as usize;
        if !(1..=16).contains(&n) || plain[16 - n..].iter().any(|b| *b as usize != n) {
            return Err(bad_decrypt());
        }
        plain.truncate(16 - n);
        Ok(plain)
    }

    fn mac(&mut self) -> Option<&mut Mac> {
        match &mut self.mode {
            Mode::Gcm(_, mac, _) | Mode::ChaCha(_, mac) => mac.as_mut(),
            _ => None,
        }
    }

    /// `false` once text has been authenticated, or without a tag to add to.
    fn set_aad(&mut self, aad: &[u8]) -> bool {
        match self.mac().filter(|m| !m.text_begun) {
            Some(mac) => {
                mac.aad(aad);
                true
            }
            None => false,
        }
    }

    fn set_tag(&mut self, tag: &[u8]) -> Result<bool, String> {
        let gcm = matches!(self.mode, Mode::Gcm(..));
        if self.mac().is_none() || self.tag.is_some() {
            return Ok(false);
        }
        let fits = match self.tag_len {
            Some(n) => tag.len() == n,
            None if gcm => gcm_tag_len(tag.len()),
            None => tag.len() == 16,
        };
        if !fits {
            return Err(bad_tag_len(tag.len()));
        }
        self.tag = Some(tag.to_vec());
        Ok(true)
    }
}

fn gcm_tag_len(n: usize) -> bool {
    matches!(n, 4 | 8 | 12..=16)
}

fn bad_tag_len(n: usize) -> String {
    coded_error(
        "TypeError",
        "ERR_CRYPTO_INVALID_AUTH_TAG",
        &format!("Invalid authentication tag length: {n}"),
    )
}

fn bad_decrypt() -> String {
    coded_error(
        "Error",
        "ERR_OSSL_BAD_DECRYPT",
        "error:1C800064:Provider routines::bad decrypt",
    )
}

/// SP 800-38D: `H = E(0)`, and `J0` is the IV with a counter of one, or the
/// GHASH of an IV that is not 96 bits long.
fn gcm_mode(aes: Aes, iv: &[u8]) -> Mode {
    let hash_key = aes.encrypt(&[0; 16]);
    let ghash = || Polynomial::Ghash(ghash::GHash::new(&GenericArray::from(hash_key)));
    let j0: Block = if iv.len() == 12 {
        std::array::from_fn(|i| match i {
            0..=11 => iv[i],
            15 => 1,
            _ => 0,
        })
    } else {
        // `finish` appends the lengths block: no AAD, then the IV's bits.
        let mut mac = Mac::new(ghash());
        mac.text(iv);
        mac.finish()
    };
    let mask = aes.encrypt(&j0);
    let mut stream = CounterStream::new(aes, j0, 4);
    stream.increment();
    Mode::Gcm(stream, Some(Mac::new(ghash())), mask)
}

/// RFC 8439: the first key-stream block keys the MAC and the text starts at the
/// second.
fn chacha_mode(key: &[u8], iv: &[u8]) -> Mode {
    let mut stream =
        chacha20::ChaCha20::new(GenericArray::from_slice(key), GenericArray::from_slice(iv));
    let mut mac_key = [0u8; 32];
    stream.apply_keystream(&mut mac_key);
    stream.seek(64u32);
    let mac = poly1305::Poly1305::new(GenericArray::from_slice(&mac_key));
    Mode::ChaCha(
        Box::new(stream),
        Some(Mac::new(Polynomial::Poly1305(Box::new(mac)))),
    )
}
