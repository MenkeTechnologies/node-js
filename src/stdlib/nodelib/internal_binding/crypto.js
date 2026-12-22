'use strict';

// `internalBinding('crypto')`: the `Hash`, `Hmac` and `CipherBase` handles of
// node's crypto_hash.cc, crypto_hmac.cc and crypto_cipher.cc. The running state
// is native and named by an id (`src/stdlib/crypto_handle.rs`), which finishing
// releases.

const native = internalBinding('crypto_handle');
const { codes: { ERR_CRYPTO_INVALID_STATE } } = require('internal/errors');

const encoded = (bytes, encoding) =>
  (encoding && encoding !== 'buffer' ? bytes.toString(encoding) : bytes);

class Hash {
  #id;
  #digest;

  constructor(algorithm, length) {
    if (algorithm instanceof Hash) {
      this.#id = native.copy(algorithm.#id);
      if (length !== undefined) native.setLength(this.#id, length);
    } else {
      this.#id = native.hashOpen(algorithm, length);
    }
  }
  update(data, encoding) {
    if (this.#digest !== undefined) return false;
    native.update(this.#id, data, encoding);
    return true;
  }
  // Kept: a digest a stream has pushed is still there for `digest()`.
  digest(encoding) {
    this.#digest ??= native.digest(this.#id);
    return encoded(this.#digest, encoding);
  }
}

class Hmac {
  #id;

  init(algorithm, key) {
    this.#id = native.hmacOpen(algorithm, key);
  }
  update(data, encoding) {
    if (this.#id === undefined) return false;
    native.update(this.#id, data, encoding);
    return true;
  }
  digest(encoding) {
    const id = this.#id;
    this.#id = undefined;
    return encoded(id === undefined ? Buffer.alloc(0) : native.digest(id), encoding);
  }
}

class CipherBase {
  #id;
  #tag;

  constructor(isEncrypt, cipher, key, iv, authTagLength) {
    this.#id = native.cipherOpen(cipher, isEncrypt, key, iv, authTagLength);
  }
  update(data, encoding) {
    if (this.#id === undefined)
      throw new Error('Trying to add data in unsupported state');
    return native.cipherUpdate(this.#id, data, encoding);
  }
  final() {
    if (this.#id === undefined) throw new ERR_CRYPTO_INVALID_STATE();
    const id = this.#id;
    this.#id = undefined;
    const { 0: out, 1: tag } = native.cipherFinal(id);
    this.#tag = tag;
    return out;
  }
  setAutoPadding(on) {
    if (this.#id === undefined) return false;
    native.setAutoPadding(this.#id, on);
    return true;
  }
  getAuthTag() {
    return this.#tag;
  }
  setAuthTag(tag) {
    return this.#id !== undefined && native.setAuthTag(this.#id, tag);
  }
  setAAD(aad) {
    return this.#id !== undefined && native.setAAD(this.#id, aad);
  }
}

function oneShotDigest(algorithm, id, cache, input, encoding, encodingId, length) {
  const hash = new Hash(algorithm, length);
  hash.update(input);
  return hash.digest(encoding);
}

function getCipherInfo(nameOrNid, keyLength, ivLength) {
  return native.cipherInfo(nameOrNid, keyLength, ivLength);
}

module.exports = { Hash, Hmac, CipherBase, oneShotDigest, getCipherInfo };
