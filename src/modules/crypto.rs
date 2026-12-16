//! `_crypto` builtin module; native primitives backing `libs/crypto.zu`.
//!
//! `libs/crypto.zu` is the user-facing `crypto` module: it defines
//! `CryptoError`, the `aes_gcm`/`aes_cbc`/`chacha20`/`rsa`/`ecdsa`/
//! `ed25519`/`x25519`/`argon2` namespace objects, and `hkdf`/`random_bytes`,
//! all as thin Zuri wrappers that immediately delegate to `_crypto.*`
//! natives (see that file's own doc comments for the exact call shape
//! each wrapper uses). This module is that native backing.
//!
//! ## Key encoding
//!
//! Asymmetric keys are exchanged with Zuri code as PEM strings:
//! PKCS#8 (`-----BEGIN PRIVATE KEY-----`) for private keys, SubjectPublicKeyInfo
//! (`-----BEGIN PUBLIC KEY-----`) for public keys; the same formats
//! OpenSSL produces and reads by default, so keys generated here are
//! usable with any other standard tool. The EC, Ed25519 and X25519
//! functions also take raw key bytes, which is how protocols such as SSH
//! carry keys; `crypto_util` holds those and the other building blocks. X25519 has no crate-level PKCS8/
//! SPKI support in `x25519-dalek`, so this module hand-encodes the (fixed-
//! size, RFC 8410) DER for that one case: see `x25519_der`.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{
  Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use cbc::cipher::block_padding::{NoPadding, Padding, Pkcs7};
use cbc::cipher::consts::U16;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use ecdsa::signature::{Signer as EcdsaSigner, Verifier as EcdsaVerifier};
use ed25519_dalek::pkcs8::{
  DecodePrivateKey as EdDecodePrivateKey, DecodePublicKey as EdDecodePublicKey,
  EncodePrivateKey as EdEncodePrivateKey, EncodePublicKey as EdEncodePublicKey,
};
use hkdf::Hkdf;
use p256::pkcs8::LineEnding;
use rand::rngs::OsRng;
use rand_core::RngCore;
use rsa::signature::{RandomizedSigner, SignatureEncoding, Verifier as RsaVerifierTrait};
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};

use crate::builtins::enforce::ArgType;
use crate::modules::crypto_util as util;
use crate::modules::{BuiltinModuleDef, native, optional_bool};
use crate::vm::object::ZuriContext;
use crate::vm::value::Value;
use crate::vm::vm::VM;
use crate::{
  enforce_arg_count, enforce_arg_range, enforce_arg_type, enforce_arg_type_any_of,
  enforce_arg_type_opt,
};

pub static MODULE: BuiltinModuleDef = BuiltinModuleDef {
  name: "_crypto",
  build,
};

fn build(vm: &mut VM) -> Vec<(&'static str, Value)> {
  vec![
    (
      "random_bytes",
      native(vm, "random_bytes", 1, false, random_bytes_fn),
    ),
    // AES-GCM
    (
      "aes_gcm_encrypt",
      native(vm, "aes_gcm_encrypt", 3, true, aes_gcm_encrypt_fn),
    ),
    (
      "aes_gcm_decrypt",
      native(vm, "aes_gcm_decrypt", 3, true, aes_gcm_decrypt_fn),
    ),
    // AES-CBC
    (
      "aes_cbc_encrypt",
      native(vm, "aes_cbc_encrypt", 3, true, aes_cbc_encrypt_fn),
    ),
    (
      "aes_cbc_decrypt",
      native(vm, "aes_cbc_decrypt", 3, true, aes_cbc_decrypt_fn),
    ),
    // ChaCha20-Poly1305
    (
      "chacha20_encrypt",
      native(vm, "chacha20_encrypt", 3, true, chacha20_encrypt_fn),
    ),
    (
      "chacha20_decrypt",
      native(vm, "chacha20_decrypt", 3, true, chacha20_decrypt_fn),
    ),
    // RSA
    (
      "rsa_generate",
      native(vm, "rsa_generate", 1, false, rsa_generate_fn),
    ),
    // Both carry the same optional trailing OAEP digest argument as the
    // signing pair below, so both are variadic for the same reason.
    (
      "rsa_encrypt",
      native(vm, "rsa_encrypt", 2, true, rsa_encrypt_fn),
    ),
    (
      "rsa_decrypt",
      native(vm, "rsa_decrypt", 2, true, rsa_decrypt_fn),
    ),
    // min_arity is a floor, not an exact count, once `variadic` is set --
    // the trailing hash-algorithm arg is optional (defaults to sha256 in
    // the function body), so both take one more than their old fixed count.
    ("rsa_sign", native(vm, "rsa_sign", 2, true, rsa_sign_fn)),
    (
      "rsa_verify",
      native(vm, "rsa_verify", 3, true, rsa_verify_fn),
    ),
    (
      "rsa_public_key_from_jwk",
      native(
        vm,
        "rsa_public_key_from_jwk",
        2,
        false,
        rsa_public_key_from_jwk_fn,
      ),
    ),
    (
      "ec_public_key_from_jwk",
      native(
        vm,
        "ec_public_key_from_jwk",
        3,
        false,
        ec_public_key_from_jwk_fn,
      ),
    ),
    (
      "ed25519_public_key_from_jwk",
      native(
        vm,
        "ed25519_public_key_from_jwk",
        1,
        false,
        ed25519_public_key_from_jwk_fn,
      ),
    ),
    // ECDSA and ECDH, with keys as PEM or raw bytes
    (
      "ecdsa_generate",
      native(vm, "ecdsa_generate", 1, false, util::ecdsa_generate_fn),
    ),
    (
      "ecdsa_sign",
      native(vm, "ecdsa_sign", 2, true, util::ecdsa_sign_fn),
    ),
    (
      "ecdsa_verify",
      native(vm, "ecdsa_verify", 3, true, util::ecdsa_verify_fn),
    ),
    (
      "ecdh_generate",
      native(vm, "ecdh_generate", 1, false, util::ecdh_generate_fn),
    ),
    (
      "ecdh_exchange",
      native(vm, "ecdh_exchange", 2, false, util::ecdh_exchange_fn),
    ),
    // Stream ciphers, MACs and comparison
    (
      "aes_ctr_new",
      native(vm, "aes_ctr_new", 2, false, util::aes_ctr_new_fn),
    ),
    (
      "aes_ctr_apply",
      native(vm, "aes_ctr_apply", 2, false, util::aes_ctr_apply_fn),
    ),
    (
      "chacha20_stream",
      native(vm, "chacha20_stream", 3, true, util::chacha20_stream_fn),
    ),
    (
      "poly1305",
      native(vm, "poly1305", 2, false, util::poly1305_fn),
    ),
    ("hmac", native(vm, "hmac", 3, false, util::hmac_fn)),
    (
      "secure_equals",
      native(vm, "secure_equals", 2, false, util::secure_equals_fn),
    ),
    // ML-KEM-768
    (
      "mlkem768_generate",
      native(
        vm,
        "mlkem768_generate",
        0,
        false,
        util::mlkem768_generate_fn,
      ),
    ),
    (
      "mlkem768_encapsulate",
      native(
        vm,
        "mlkem768_encapsulate",
        1,
        false,
        util::mlkem768_encapsulate_fn,
      ),
    ),
    (
      "mlkem768_decapsulate",
      native(
        vm,
        "mlkem768_decapsulate",
        2,
        false,
        util::mlkem768_decapsulate_fn,
      ),
    ),
    // Key derivation and key formats
    (
      "bcrypt_pbkdf",
      native(vm, "bcrypt_pbkdf", 4, false, util::bcrypt_pbkdf_fn),
    ),
    (
      "key_from_pem",
      native(vm, "key_from_pem", 1, true, util::key_from_pem_fn),
    ),
    (
      "key_to_pem",
      native(vm, "key_to_pem", 2, true, util::key_to_pem_fn),
    ),
    // Ed25519
    (
      "ed25519_generate",
      native(vm, "ed25519_generate", 0, false, ed25519_generate_fn),
    ),
    (
      "ed25519_sign",
      native(vm, "ed25519_sign", 2, false, ed25519_sign_fn),
    ),
    (
      "ed25519_verify",
      native(vm, "ed25519_verify", 3, false, ed25519_verify_fn),
    ),
    // X25519
    (
      "x25519_generate",
      native(vm, "x25519_generate", 0, false, x25519_generate_fn),
    ),
    (
      "x25519_exchange",
      native(vm, "x25519_exchange", 2, false, x25519_exchange_fn),
    ),
    // Sealed boxes
    (
      "sealed_box_seal",
      native(vm, "sealed_box_seal", 2, false, sealed_box_seal_fn),
    ),
    (
      "sealed_box_open",
      native(vm, "sealed_box_open", 2, false, sealed_box_open_fn),
    ),
    // Argon2id
    (
      "argon2_hash",
      native(vm, "argon2_hash", 2, true, argon2_hash_fn),
    ),
    (
      "argon2_verify",
      native(vm, "argon2_verify", 2, false, argon2_verify_fn),
    ),
    // bcrypt (backs libs/bcrypt.zu, a separate top-level module)
    (
      "bcrypt_hash",
      native(vm, "bcrypt_hash", 2, false, bcrypt_hash_fn),
    ),
    (
      "bcrypt_verify",
      native(vm, "bcrypt_verify", 2, false, bcrypt_verify_fn),
    ),
    // HKDF-SHA256
    ("hkdf", native(vm, "hkdf", 4, false, hkdf_fn)),
  ]
}

// Shared helpers

fn crypto_err(context: &str, e: impl std::fmt::Display) -> String {
  format!("crypto: {}: {}", context, e)
}

fn make_keypair_dict(ctx: &mut ZuriContext, private_pem: String, public_pem: String) -> Value {
  let priv_key = ctx.heap().alloc_string("private_pem");
  let priv_val = ctx.heap().alloc_string(private_pem);
  let pub_key = ctx.heap().alloc_string("public_pem");
  let pub_val = ctx.heap().alloc_string(public_pem);
  ctx
    .heap()
    .alloc_dict(vec![(priv_key, priv_val), (pub_key, pub_val)])
}

fn make_keypair_dict_raw(
  ctx: &mut ZuriContext,
  private_pem: String,
  public_pem: String,
  private_raw: Vec<u8>,
  public_raw: Vec<u8>,
) -> Value {
  let mut pairs = Vec::with_capacity(4);
  for (key, value) in [("private_pem", private_pem), ("public_pem", public_pem)] {
    let key = ctx.heap().alloc_string(key);
    let value = ctx.heap().alloc_string(value);
    pairs.push((key, value));
  }
  for (key, value) in [("private_key", private_raw), ("public_key", public_raw)] {
    let key = ctx.heap().alloc_string(key);
    let value = ctx.heap().alloc_bytes(value);
    pairs.push((key, value));
  }
  ctx.heap().alloc_dict(pairs)
}

// random_bytes

fn random_bytes_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::Number);

  let n = ctx.args[0].as_number();
  if n.fract() != 0.0 || n < 1.0 || n > 65536.0 {
    return Err("random_bytes(): n must be an integer between 1 and 65536".to_string());
  }

  let mut buf = vec![0u8; n as usize];
  OsRng.fill_bytes(&mut buf);
  Ok(ctx.heap().alloc_bytes(buf))
}

// AES-GCM

fn aes_gcm_seal(key: &[u8], iv: &[u8], pt: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
  use aes_gcm::aead::generic_array::typenum::U12;
  use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm, Nonce};
  type Aes192Gcm = AesGcm<aes::Aes192, U12>;

  if iv.len() != 12 {
    return Err("aes_gcm: iv must be exactly 12 bytes".to_string());
  }
  let nonce = Nonce::from_slice(iv);
  let payload = Payload { msg: pt, aad };

  match key.len() {
    16 => Aes128Gcm::new_from_slice(key)
      .map_err(|e| crypto_err("invalid key", e))?
      .encrypt(nonce, payload)
      .map_err(|_| "aes_gcm: encryption failed".to_string()),
    24 => Aes192Gcm::new_from_slice(key)
      .map_err(|e| crypto_err("invalid key", e))?
      .encrypt(nonce, payload)
      .map_err(|_| "aes_gcm: encryption failed".to_string()),
    32 => Aes256Gcm::new_from_slice(key)
      .map_err(|e| crypto_err("invalid key", e))?
      .encrypt(nonce, payload)
      .map_err(|_| "aes_gcm: encryption failed".to_string()),
    n => Err(format!(
      "aes_gcm: key must be 16, 24, or 32 bytes, got {}",
      n
    )),
  }
}

fn aes_gcm_open(key: &[u8], iv: &[u8], ct: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
  use aes_gcm::aead::generic_array::typenum::U12;
  use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm, Nonce};
  type Aes192Gcm = AesGcm<aes::Aes192, U12>;

  if iv.len() != 12 {
    return Err("aes_gcm: iv must be exactly 12 bytes".to_string());
  }
  let nonce = Nonce::from_slice(iv);
  let payload = Payload { msg: ct, aad };
  let fail =
    || "aes_gcm: authentication failed (wrong key/iv/aad or corrupt ciphertext)".to_string();

  match key.len() {
    16 => Aes128Gcm::new_from_slice(key)
      .map_err(|e| crypto_err("invalid key", e))?
      .decrypt(nonce, payload)
      .map_err(|_| fail()),
    24 => Aes192Gcm::new_from_slice(key)
      .map_err(|e| crypto_err("invalid key", e))?
      .decrypt(nonce, payload)
      .map_err(|_| fail()),
    32 => Aes256Gcm::new_from_slice(key)
      .map_err(|e| crypto_err("invalid key", e))?
      .decrypt(nonce, payload)
      .map_err(|_| fail()),
    n => Err(format!(
      "aes_gcm: key must be 16, 24, or 32 bytes, got {}",
      n
    )),
  }
}

fn read_aad(ctx: &ZuriContext, idx: usize) -> Result<Vec<u8>, String> {
  match ctx.args.get(idx) {
    None => Ok(Vec::new()),
    Some(v) if v.is_nil() => Ok(Vec::new()),
    Some(v) if v.is_bytes() => Ok(v.as_bytes()),
    Some(v) => Err(format!("aad must be bytes or nil, got {}", v.type_name())),
  }
}

fn aes_gcm_encrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();
  let aad = read_aad(ctx, 3)?;

  // Only the payload is unbounded here; keys, IVs and nonces are a
  // handful of bytes, so they stay plain copies rather than nesting a
  // closure each. The borrow ends at the closure boundary, before the
  // `ctx.heap()` allocation below: a collection can move an object out
  // from under a live borrow, so one must never span the other.
  let ct = ctx.args[2].with_bytes(|pt| aes_gcm_seal(&key, &iv, pt, &aad))?;
  Ok(ctx.heap().alloc_bytes(ct))
}

fn aes_gcm_decrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();
  let aad = read_aad(ctx, 3)?;

  let pt = ctx.args[2].with_bytes(|ct| aes_gcm_open(&key, &iv, ct, &aad))?;
  Ok(ctx.heap().alloc_bytes(pt))
}

// AES-CBC (PKCS#7)

/// `cipher` 0.4's `BlockEncryptMut`/`BlockDecryptMut` only give a
/// BUFFER-based padded API (`encrypt_padded_mut`/`decrypt_padded_mut`,
/// operating in place on a caller-supplied `&mut [u8]` and handing back a
/// sub-slice of it); there is no `_vec_mut` convenience method on
/// `cbc::Encryptor`/`Decryptor` themselves. This builds that buffer by
/// hand: encryption needs room for up to one extra PKCS#7 block
/// (`pt.len()` is never itself a valid final length once padded, so at
/// least one full block of padding is always added), decryption can
/// reuse the ciphertext's own length as an upper bound (padding removal
/// only ever shrinks it).
fn aes_cbc_encrypt_bytes<P: Padding<U16>>(
  key: &[u8],
  iv: &[u8],
  pt: &[u8],
) -> Result<Vec<u8>, String> {
  use aes::{Aes128, Aes192, Aes256};
  use cbc::Encryptor;

  const BLOCK_SIZE: usize = 16;
  if iv.len() != 16 {
    return Err("aes_cbc: iv must be exactly 16 bytes".to_string());
  }

  let mut buf = vec![0u8; pt.len() + BLOCK_SIZE];
  buf[..pt.len()].copy_from_slice(pt);
  let pad_err = || "aes_cbc: padding error".to_string();

  let ct_len = match key.len() {
    16 => Encryptor::<Aes128>::new_from_slices(key, iv)
      .map_err(|e| crypto_err("invalid key/iv", e))?
      .encrypt_padded_mut::<P>(&mut buf, pt.len())
      .map_err(|_| pad_err())?
      .len(),
    24 => Encryptor::<Aes192>::new_from_slices(key, iv)
      .map_err(|e| crypto_err("invalid key/iv", e))?
      .encrypt_padded_mut::<P>(&mut buf, pt.len())
      .map_err(|_| pad_err())?
      .len(),
    32 => Encryptor::<Aes256>::new_from_slices(key, iv)
      .map_err(|e| crypto_err("invalid key/iv", e))?
      .encrypt_padded_mut::<P>(&mut buf, pt.len())
      .map_err(|_| pad_err())?
      .len(),
    n => {
      return Err(format!(
        "aes_cbc: key must be 16, 24, or 32 bytes, got {}",
        n
      ));
    },
  };
  buf.truncate(ct_len);
  Ok(buf)
}

fn aes_cbc_decrypt_bytes<P: Padding<U16>>(
  key: &[u8],
  iv: &[u8],
  ct: &[u8],
) -> Result<Vec<u8>, String> {
  use aes::{Aes128, Aes192, Aes256};
  use cbc::Decryptor;

  if iv.len() != 16 {
    return Err("aes_cbc: iv must be exactly 16 bytes".to_string());
  }
  let fail = || "aes_cbc: decryption failed (wrong key/iv or corrupt padding)".to_string();

  let mut buf = ct.to_vec();
  let pt_len = match key.len() {
    16 => Decryptor::<Aes128>::new_from_slices(key, iv)
      .map_err(|e| crypto_err("invalid key/iv", e))?
      .decrypt_padded_mut::<P>(&mut buf)
      .map_err(|_| fail())?
      .len(),
    24 => Decryptor::<Aes192>::new_from_slices(key, iv)
      .map_err(|e| crypto_err("invalid key/iv", e))?
      .decrypt_padded_mut::<P>(&mut buf)
      .map_err(|_| fail())?
      .len(),
    32 => Decryptor::<Aes256>::new_from_slices(key, iv)
      .map_err(|e| crypto_err("invalid key/iv", e))?
      .decrypt_padded_mut::<P>(&mut buf)
      .map_err(|_| fail())?
      .len(),
    n => {
      return Err(format!(
        "aes_cbc: key must be 16, 24, or 32 bytes, got {}",
        n
      ));
    },
  };
  buf.truncate(pt_len);
  Ok(buf)
}

/// The optional fourth argument says whether PKCS#7 padding is added on
/// encryption and removed on decryption. Without it the data must be a
/// whole number of blocks, as in formats that pad it themselves.
fn aes_cbc_padding(ctx: &ZuriContext, length: usize) -> Result<bool, String> {
  let padded = optional_bool(ctx, 3, true)?;

  if !padded && length % 16 != 0 {
    return Err(format!(
      "aes_cbc: without padding the data must be a multiple of 16 bytes, got {}",
      length
    ));
  }

  Ok(padded)
}

fn aes_cbc_encrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();
  let padded = aes_cbc_padding(ctx, ctx.args[2].as_bytes().len())?;
  let ct = ctx.args[2].with_bytes(|pt| {
    if padded {
      aes_cbc_encrypt_bytes::<Pkcs7>(&key, &iv, pt)
    } else {
      aes_cbc_encrypt_bytes::<NoPadding>(&key, &iv, pt)
    }
  })?;
  Ok(ctx.heap().alloc_bytes(ct))
}

fn aes_cbc_decrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();
  let padded = aes_cbc_padding(ctx, ctx.args[2].as_bytes().len())?;
  let pt = ctx.args[2].with_bytes(|ct| {
    if padded {
      aes_cbc_decrypt_bytes::<Pkcs7>(&key, &iv, ct)
    } else {
      aes_cbc_decrypt_bytes::<NoPadding>(&key, &iv, ct)
    }
  })?;
  Ok(ctx.heap().alloc_bytes(pt))
}

// ChaCha20-Poly1305

fn chacha20_encrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use chacha20poly1305::{ChaCha20Poly1305, KeyInit as ChaKeyInit, Nonce};

  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();
  let pt = ctx.args[2].as_bytes();
  let aad = read_aad(ctx, 3)?;

  if key.len() != 32 {
    return Err(format!(
      "chacha20: key must be exactly 32 bytes, got {}",
      key.len()
    ));
  }
  if iv.len() != 12 {
    return Err(format!(
      "chacha20: iv must be exactly 12 bytes, got {}",
      iv.len()
    ));
  }

  let cipher = ChaCha20Poly1305::new_from_slice(&key).map_err(|e| crypto_err("invalid key", e))?;
  let nonce = Nonce::from_slice(&iv);
  let ct = cipher
    .encrypt(
      nonce,
      Payload {
        msg: &pt,
        aad: &aad,
      },
    )
    .map_err(|_| "chacha20: encryption failed".to_string())?;
  Ok(ctx.heap().alloc_bytes(ct))
}

fn chacha20_decrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use chacha20poly1305::{ChaCha20Poly1305, KeyInit as ChaKeyInit, Nonce};

  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();
  let ct = ctx.args[2].as_bytes();
  let aad = read_aad(ctx, 3)?;

  if key.len() != 32 {
    return Err(format!(
      "chacha20: key must be exactly 32 bytes, got {}",
      key.len()
    ));
  }
  if iv.len() != 12 {
    return Err(format!(
      "chacha20: iv must be exactly 12 bytes, got {}",
      iv.len()
    ));
  }

  let cipher = ChaCha20Poly1305::new_from_slice(&key).map_err(|e| crypto_err("invalid key", e))?;
  let nonce = Nonce::from_slice(&iv);
  let pt = cipher
    .decrypt(
      nonce,
      Payload {
        msg: &ct,
        aad: &aad,
      },
    )
    .map_err(|_| {
      "chacha20: authentication failed (wrong key/iv/aad or corrupt ciphertext)".to_string()
    })?;
  Ok(ctx.heap().alloc_bytes(pt))
}

// RSA (OAEP encryption, PSS signatures)

fn rsa_generate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};
  use rsa::{RsaPrivateKey, RsaPublicKey};

  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::Number);

  let bits = ctx.args[0].as_number() as i64;
  if bits != 2048 && bits != 3072 && bits != 4096 {
    return Err("rsa_generate(): bits must be 2048, 3072 or 4096".to_string());
  }

  let priv_key = RsaPrivateKey::new(&mut OsRng, bits as usize)
    .map_err(|e| crypto_err("key generation failed", e))?;
  let pub_key = RsaPublicKey::from(&priv_key);

  let priv_pem = priv_key
    .to_pkcs8_pem(LineEnding::LF)
    .map_err(|e| crypto_err("could not encode private key", e))?
    .to_string();
  let pub_pem = pub_key
    .to_public_key_pem(LineEnding::LF)
    .map_err(|e| crypto_err("could not encode public key", e))?;

  Ok(make_keypair_dict(ctx, priv_pem, pub_pem))
}

fn rsa_encrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::pkcs8::DecodePublicKey;
  use rsa::{Oaep, RsaPublicKey};

  enforce_arg_range!(ctx, 2, 3);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  let hash = oaep_hash_arg(ctx, 2)?;

  let pub_key = RsaPublicKey::from_public_key_pem(ctx.args[0].as_str())
    .map_err(|e| crypto_err("invalid public key", e))?;
  let ct = ctx.args[1]
    .with_bytes(|pt| match hash {
      "sha1" => pub_key.encrypt(&mut OsRng, Oaep::new::<Sha1>(), pt),
      "sha384" => pub_key.encrypt(&mut OsRng, Oaep::new::<Sha384>(), pt),
      "sha512" => pub_key.encrypt(&mut OsRng, Oaep::new::<Sha512>(), pt),
      _ => pub_key.encrypt(&mut OsRng, Oaep::new::<Sha256>(), pt),
    })
    .map_err(|e| crypto_err("encryption failed", e))?;
  Ok(ctx.heap().alloc_bytes(ct))
}

fn rsa_decrypt_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::pkcs8::DecodePrivateKey;
  use rsa::{Oaep, RsaPrivateKey};

  enforce_arg_range!(ctx, 2, 3);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  let hash = oaep_hash_arg(ctx, 2)?;

  let priv_key = RsaPrivateKey::from_pkcs8_pem(ctx.args[0].as_str())
    .map_err(|e| crypto_err("invalid private key", e))?;
  let pt = ctx.args[1]
    .with_bytes(|ct| match hash {
      "sha1" => priv_key.decrypt(Oaep::new::<Sha1>(), ct),
      "sha384" => priv_key.decrypt(Oaep::new::<Sha384>(), ct),
      "sha512" => priv_key.decrypt(Oaep::new::<Sha512>(), ct),
      _ => priv_key.decrypt(Oaep::new::<Sha256>(), ct),
    })
    .map_err(|e| crypto_err("decryption failed", e))?;
  Ok(ctx.heap().alloc_bytes(pt))
}

/// The OAEP digest argument shared by `rsa_encrypt` and `rsa_decrypt`.
///
/// Wider than `rsa_hash_arg` by one name: OAEP over SHA-1 is still what
/// several protocols specify on the wire (MySQL's `caching_sha2_password`
/// is the one that brought it here), and refusing it would mean a client
/// simply cannot talk to those servers. It stays out of `rsa_hash_arg`
/// deliberately, so the choice is available where interoperability
/// demands it without becoming available for signing, where nothing
/// demands it and SHA-1's collision resistance is what would be at stake.
fn oaep_hash_arg(ctx: &ZuriContext, idx: usize) -> Result<&'static str, String> {
  match ctx.args.get(idx) {
    None => Ok("sha256"),
    Some(v) if v.is_nil() => Ok("sha256"),
    Some(v) if !v.is_string() => Err(format!(
      "{}() expects argument {} to be a string, got {}",
      ctx.name,
      idx + 1,
      v.type_name()
    )),
    Some(v) => match v.as_str() {
      "sha1" => Ok("sha1"),
      "sha256" => Ok("sha256"),
      "sha384" => Ok("sha384"),
      "sha512" => Ok("sha512"),
      other => Err(format!(
        "{}(): hash must be \"sha1\", \"sha256\", \"sha384\", or \"sha512\", got \"{}\"",
        ctx.name, other
      )),
    },
  }
}

/// Reads an optional trailing hash-algorithm-name argument
/// (`"sha256"`/`"sha384"`/`"sha512"`, case-sensitive, matching every
/// other lowercase algorithm-name string this module already accepts
/// elsewhere), defaulting to `"sha256"` when the caller omits it --
/// existing callers written before PS384/PS512 existed keep signing
/// with the same digest they always did.
fn rsa_hash_arg(ctx: &ZuriContext, idx: usize) -> Result<&'static str, String> {
  match ctx.args.get(idx) {
    // Both a truly omitted argument AND one explicitly passed as `nil`
    // mean "use the default": `crypto.zu`'s own `sign(secret, message,
    // hash)` wrapper always passes a real (possibly-nil) positional value
    // through to this native, it never actually omits the argument, even
    // when ITS OWN caller left `hash` out.
    None => Ok("sha256"),
    Some(v) if v.is_nil() => Ok("sha256"),
    Some(v) if !v.is_string() => Err(format!(
      "{}() expects argument {} to be a string, got {}",
      ctx.name,
      idx + 1,
      v.type_name()
    )),
    Some(v) => match v.as_str() {
      "sha1" => Ok("sha1"),
      "sha256" => Ok("sha256"),
      "sha384" => Ok("sha384"),
      "sha512" => Ok("sha512"),
      other => Err(format!(
        "{}(): hash must be \"sha1\", \"sha256\", \"sha384\", or \"sha512\", got \"{}\"",
        ctx.name, other
      )),
    },
  }
}

/// Which RSA signature scheme to use. PSS is the modern one and stays
/// the default; PKCS#1 v1.5 is what the older standards specify, and a
/// protocol that names it (DKIM among them) will not accept anything
/// else.
fn rsa_padding_arg(ctx: &ZuriContext, idx: usize) -> Result<&'static str, String> {
  match ctx.args.get(idx) {
    None => Ok("pss"),
    Some(v) if v.is_nil() => Ok("pss"),
    Some(v) if !v.is_string() => Err(format!(
      "{}() expects argument {} to be a string, got {}",
      ctx.name,
      idx + 1,
      v.type_name()
    )),
    Some(v) => match v.as_str() {
      "pss" => Ok("pss"),
      "pkcs1" => Ok("pkcs1"),
      other => Err(format!(
        "{}(): padding must be \"pss\" or \"pkcs1\", got \"{}\"",
        ctx.name, other
      )),
    },
  }
}

fn rsa_sign_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::RsaPrivateKey;
  use rsa::pkcs1v15::SigningKey as Pkcs1SigningKey;
  use rsa::pkcs8::DecodePrivateKey;
  use rsa::pss::SigningKey;

  enforce_arg_range!(ctx, 2, 4);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  let hash = rsa_hash_arg(ctx, 2)?;
  let padding = rsa_padding_arg(ctx, 3)?;

  let priv_key = RsaPrivateKey::from_pkcs8_pem(ctx.args[0].as_str())
    .map_err(|e| crypto_err("invalid private key", e))?;
  let sig = ctx.args[1].with_bytes(|message| match (padding, hash) {
    ("pkcs1", "sha1") => Pkcs1SigningKey::<Sha1>::new(priv_key)
      .sign(message)
      .to_vec(),
    (_, "sha1") => SigningKey::<Sha1>::new(priv_key)
      .sign_with_rng(&mut OsRng, message)
      .to_vec(),
    ("pkcs1", "sha384") => Pkcs1SigningKey::<Sha384>::new(priv_key)
      .sign(message)
      .to_vec(),
    ("pkcs1", "sha512") => Pkcs1SigningKey::<Sha512>::new(priv_key)
      .sign(message)
      .to_vec(),
    ("pkcs1", _) => Pkcs1SigningKey::<Sha256>::new(priv_key)
      .sign(message)
      .to_vec(),
    (_, "sha384") => SigningKey::<Sha384>::new(priv_key)
      .sign_with_rng(&mut OsRng, message)
      .to_vec(),
    (_, "sha512") => SigningKey::<Sha512>::new(priv_key)
      .sign_with_rng(&mut OsRng, message)
      .to_vec(),
    _ => SigningKey::<Sha256>::new(priv_key)
      .sign_with_rng(&mut OsRng, message)
      .to_vec(),
  });
  Ok(ctx.heap().alloc_bytes(sig))
}

fn rsa_verify_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::RsaPublicKey;
  use rsa::pkcs1v15::{Signature as Pkcs1Signature, VerifyingKey as Pkcs1VerifyingKey};
  use rsa::pkcs8::DecodePublicKey;
  use rsa::pss::{Signature as PssSignature, VerifyingKey};

  enforce_arg_range!(ctx, 3, 5);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);
  let hash = rsa_hash_arg(ctx, 3)?;
  let padding = rsa_padding_arg(ctx, 4)?;

  let pub_key = RsaPublicKey::from_public_key_pem(ctx.args[0].as_str())
    .map_err(|e| crypto_err("invalid public key", e))?;
  let message = ctx.args[1].as_bytes();
  let sig_bytes = ctx.args[2].as_bytes();

  if padding == "pkcs1" {
    let ok = match Pkcs1Signature::try_from(sig_bytes.as_slice()) {
      Ok(sig) => match hash {
        "sha1" => {
          RsaVerifierTrait::verify(&Pkcs1VerifyingKey::<Sha1>::new(pub_key), &message, &sig).is_ok()
        },
        "sha384" => {
          RsaVerifierTrait::verify(&Pkcs1VerifyingKey::<Sha384>::new(pub_key), &message, &sig)
            .is_ok()
        },
        "sha512" => {
          RsaVerifierTrait::verify(&Pkcs1VerifyingKey::<Sha512>::new(pub_key), &message, &sig)
            .is_ok()
        },
        _ => RsaVerifierTrait::verify(&Pkcs1VerifyingKey::<Sha256>::new(pub_key), &message, &sig)
          .is_ok(),
      },
      Err(_) => false,
    };

    return Ok(Value::bool(ok));
  }

  let ok = match PssSignature::try_from(sig_bytes.as_slice()) {
    Ok(sig) => match hash {
      "sha1" => {
        RsaVerifierTrait::verify(&VerifyingKey::<Sha1>::new(pub_key), &message, &sig).is_ok()
      },
      "sha384" => {
        RsaVerifierTrait::verify(&VerifyingKey::<Sha384>::new(pub_key), &message, &sig).is_ok()
      },
      "sha512" => {
        RsaVerifierTrait::verify(&VerifyingKey::<Sha512>::new(pub_key), &message, &sig).is_ok()
      },
      _ => RsaVerifierTrait::verify(&VerifyingKey::<Sha256>::new(pub_key), &message, &sig).is_ok(),
    },
    Err(_) => false,
  };
  Ok(Value::bool(ok))
}

// JWK -> PEM conversion; backs jwt.zu's JWKS/`kid` key resolution. Each
// function takes the JWK's own raw component bytes (already base64url-
// decoded on the Zuri side, since this module otherwise deals in bytes,
// not JWK's base64url-text fields) and builds a real key object via the
// same crates used everywhere else in this file, so the resulting PEM
// round-trips through `rsa_verify`/`ecdsa_verify`/`ed25519_verify`
// exactly like a key generated by `rsa.generate()`/`ecdsa.generate()`.

fn rsa_public_key_from_jwk_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::BigUint;
  use rsa::pkcs8::EncodePublicKey;

  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);

  let n = BigUint::from_bytes_be(&ctx.args[0].as_bytes());
  let e = BigUint::from_bytes_be(&ctx.args[1].as_bytes());

  let pub_key = rsa::RsaPublicKey::new(n, e).map_err(|e| crypto_err("invalid RSA JWK", e))?;
  let pem = pub_key
    .to_public_key_pem(LineEnding::LF)
    .map_err(|e| crypto_err("could not encode public key", e))?;
  Ok(ctx.heap().alloc_string(pem))
}

fn ec_public_key_from_jwk_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 3);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let curve = ctx.args[0].as_str();
  let x = ctx.args[1].as_bytes();
  let y = ctx.args[2].as_bytes();

  let pem = match curve {
    "P-256" => {
      use p256::EncodedPoint;
      use p256::FieldBytes;
      use p256::elliptic_curve::sec1::FromEncodedPoint;
      use p256::pkcs8::EncodePublicKey;

      if x.len() != 32 || y.len() != 32 {
        return Err("ec_public_key_from_jwk(): P-256 x/y must each be 32 bytes".to_string());
      }
      let point = EncodedPoint::from_affine_coordinates(
        FieldBytes::from_slice(&x),
        FieldBytes::from_slice(&y),
        false,
      );
      let pub_key = Option::<p256::PublicKey>::from(p256::PublicKey::from_encoded_point(&point))
        .ok_or_else(|| "ec_public_key_from_jwk(): invalid P-256 point".to_string())?;
      pub_key
        .to_public_key_pem(LineEnding::LF)
        .map_err(|e| crypto_err("could not encode public key", e))?
    },
    "P-384" => {
      use p384::EncodedPoint;
      use p384::FieldBytes;
      use p384::elliptic_curve::sec1::FromEncodedPoint;
      use p384::pkcs8::EncodePublicKey;

      if x.len() != 48 || y.len() != 48 {
        return Err("ec_public_key_from_jwk(): P-384 x/y must each be 48 bytes".to_string());
      }
      let point = EncodedPoint::from_affine_coordinates(
        FieldBytes::from_slice(&x),
        FieldBytes::from_slice(&y),
        false,
      );
      let pub_key = Option::<p384::PublicKey>::from(p384::PublicKey::from_encoded_point(&point))
        .ok_or_else(|| "ec_public_key_from_jwk(): invalid P-384 point".to_string())?;
      pub_key
        .to_public_key_pem(LineEnding::LF)
        .map_err(|e| crypto_err("could not encode public key", e))?
    },
    other => {
      return Err(format!(
        "ec_public_key_from_jwk(): curve must be \"P-256\" or \"P-384\", got \"{}\"",
        other
      ));
    },
  };

  Ok(ctx.heap().alloc_string(pem))
}

fn ed25519_public_key_from_jwk_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use ed25519_dalek::VerifyingKey;

  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);

  let x = ctx.args[0].as_bytes();
  let x: [u8; 32] = x
    .as_slice()
    .try_into()
    .map_err(|_| "ed25519_public_key_from_jwk(): x must be exactly 32 bytes".to_string())?;

  let verifying_key =
    VerifyingKey::from_bytes(&x).map_err(|e| crypto_err("invalid Ed25519 JWK", e))?;
  let pem = verifying_key
    .to_public_key_pem(LineEnding::LF)
    .map_err(|e| crypto_err("could not encode public key", e))?;
  Ok(ctx.heap().alloc_string(pem))
}

// ECDSA (P-256 / P-384)

// Ed25519

fn ed25519_generate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use ed25519_dalek::SigningKey;

  enforce_arg_count!(ctx, 0);

  let signing_key = SigningKey::generate(&mut OsRng);
  let priv_pem = signing_key
    .to_pkcs8_pem(LineEnding::LF)
    .map_err(|e| crypto_err("could not encode private key", e))?
    .to_string();
  let pub_pem = signing_key
    .verifying_key()
    .to_public_key_pem(LineEnding::LF)
    .map_err(|e| crypto_err("could not encode public key", e))?;

  let raw_private = signing_key.to_bytes().to_vec();
  let raw_public = signing_key.verifying_key().to_bytes().to_vec();

  Ok(make_keypair_dict_raw(
    ctx,
    priv_pem,
    pub_pem,
    raw_private,
    raw_public,
  ))
}

/// An Ed25519 signing key from a PKCS#8 PEM, or from raw bytes: the
/// 32-byte seed, or the 64 bytes of seed and public key that OpenSSH
/// and libsodium keep.
fn ed25519_signing_key(value: &Value) -> Result<ed25519_dalek::SigningKey, String> {
  use ed25519_dalek::SigningKey;

  if value.is_bytes() {
    let raw = value.as_bytes();
    if raw.len() != 32 && raw.len() != 64 {
      return Err(format!(
        "crypto: invalid private key: a raw Ed25519 key is 32 or 64 bytes, got {}",
        raw.len()
      ));
    }
    let seed: [u8; 32] = raw[..32].try_into().unwrap();
    return Ok(SigningKey::from_bytes(&seed));
  }

  SigningKey::from_pkcs8_pem(value.as_str()).map_err(|e| crypto_err("invalid private key", e))
}

fn ed25519_sign_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);

  let signing_key = ed25519_signing_key(&ctx.args[0])?;
  let sig = ctx.args[1].with_bytes(|message| signing_key.sign(message));
  Ok(ctx.heap().alloc_bytes(sig.to_bytes().to_vec()))
}

fn ed25519_verify_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use ed25519_dalek::{Signature, VerifyingKey};

  enforce_arg_count!(ctx, 3);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let verifying_key = if ctx.args[0].is_bytes() {
    let raw: [u8; 32] = ctx.args[0]
      .as_bytes()
      .as_slice()
      .try_into()
      .map_err(|_| "crypto: invalid public key: a raw Ed25519 key is 32 bytes".to_string())?;
    VerifyingKey::from_bytes(&raw).map_err(|e| crypto_err("invalid public key", e))?
  } else {
    VerifyingKey::from_public_key_pem(ctx.args[0].as_str())
      .map_err(|e| crypto_err("invalid public key", e))?
  };
  let message = ctx.args[1].as_bytes();
  let sig_bytes = ctx.args[2].as_bytes();

  let ok = Signature::from_slice(&sig_bytes)
    .map(|sig| verifying_key.verify(&message, &sig).is_ok())
    .unwrap_or(false);
  Ok(Value::bool(ok))
}

// X25519; hand-rolled RFC 8410 PKCS#8/SPKI DER (x25519-dalek has no
// pkcs8/spki support of its own).

pub(crate) mod x25519_der {
  //! Fixed-size (X25519 keys are always exactly 32 bytes) DER templates
  //! per RFC 8410; the OID for X25519 is `1.3.101.110`, which DER-encodes
  //! (as an AlgorithmIdentifier with no parameters) to the constant 7-byte
  //! `30 05 06 03 2B 65 6E` sequence embedded in both templates below.

  /// `PrivateKeyInfo { version=0, algorithm=id-X25519, privateKey=OCTET
  /// STRING(OCTET STRING(raw)) }`; 48 bytes total for a 32-byte key.
  const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x04, 0x22, 0x04, 0x20,
  ];

  /// `SubjectPublicKeyInfo { algorithm=id-X25519, subjectPublicKey=BIT
  /// STRING(raw) }`; 44 bytes total for a 32-byte key.
  const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x03, 0x21, 0x00,
  ];

  pub fn priv_to_der(raw: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    out.extend_from_slice(&PKCS8_PREFIX);
    out.extend_from_slice(raw);
    out
  }

  pub fn priv_from_der(der: &[u8]) -> Result<[u8; 32], String> {
    if der.len() != 48 || der[..16] != PKCS8_PREFIX {
      return Err("invalid X25519 PKCS#8 private key".to_string());
    }
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&der[16..48]);
    Ok(raw)
  }

  pub fn pub_to_der(raw: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(&SPKI_PREFIX);
    out.extend_from_slice(raw);
    out
  }

  pub fn pub_from_der(der: &[u8]) -> Result<[u8; 32], String> {
    if der.len() != 44 || der[..12] != SPKI_PREFIX {
      return Err("invalid X25519 SPKI public key".to_string());
    }
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&der[12..44]);
    Ok(raw)
  }

  pub fn pem_encode(label: &str, der: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {}-----\n", label);
    for chunk in b64.as_bytes().chunks(64) {
      out.push_str(std::str::from_utf8(chunk).unwrap());
      out.push('\n');
    }
    out.push_str(&format!("-----END {}-----\n", label));
    out
  }

  pub fn pem_decode(pem: &str, label: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let begin = format!("-----BEGIN {}-----", label);
    let end = format!("-----END {}-----", label);
    let start = pem
      .find(&begin)
      .ok_or_else(|| format!("expected a PEM block labeled '{}'", label))?
      + begin.len();
    let stop = pem
      .find(&end)
      .ok_or_else(|| "malformed PEM: missing END marker".to_string())?;
    let b64: String = pem[start..stop]
      .chars()
      .filter(|c| !c.is_whitespace())
      .collect();
    base64::engine::general_purpose::STANDARD
      .decode(b64)
      .map_err(|e| format!("malformed PEM body: {}", e))
  }
}

fn x25519_generate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use x25519_dalek::{PublicKey, StaticSecret};

  enforce_arg_count!(ctx, 0);

  let secret = StaticSecret::random_from_rng(OsRng);
  let public = PublicKey::from(&secret);

  let priv_pem =
    x25519_der::pem_encode("PRIVATE KEY", &x25519_der::priv_to_der(&secret.to_bytes()));
  let pub_pem = x25519_der::pem_encode("PUBLIC KEY", &x25519_der::pub_to_der(public.as_bytes()));

  Ok(make_keypair_dict_raw(
    ctx,
    priv_pem,
    pub_pem,
    secret.to_bytes().to_vec(),
    public.as_bytes().to_vec(),
  ))
}

/// A 32-byte X25519 key from a PEM block or from the raw bytes.
fn x25519_raw(value: &Value, private: bool) -> Result<[u8; 32], String> {
  if value.is_bytes() {
    return value.as_bytes().as_slice().try_into().map_err(|_| {
      format!(
        "crypto: invalid {} key: a raw X25519 key is 32 bytes",
        if private { "private" } else { "public" }
      )
    });
  }

  if private {
    let der = x25519_der::pem_decode(value.as_str(), "PRIVATE KEY")?;
    x25519_der::priv_from_der(&der)
  } else {
    let der = x25519_der::pem_decode(value.as_str(), "PUBLIC KEY")?;
    x25519_der::pub_from_der(&der)
  }
}

fn x25519_exchange_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use x25519_dalek::{PublicKey, StaticSecret};

  enforce_arg_count!(ctx, 2);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type_any_of!(ctx, 1, [ArgType::String, ArgType::Bytes]);

  let secret = StaticSecret::from(x25519_raw(&ctx.args[0], true)?);
  let peer_public = PublicKey::from(x25519_raw(&ctx.args[1], false)?);
  let shared = x25519_shared(&secret, &peer_public)?;

  Ok(ctx.heap().alloc_bytes(shared.to_vec()))
}

fn x25519_shared(
  secret: &x25519_dalek::StaticSecret,
  peer_public: &x25519_dalek::PublicKey,
) -> Result<[u8; 32], String> {
  let shared = secret.diffie_hellman(peer_public);

  // RFC 7748 section 6.1: a peer key of small order gives an all-zero
  // secret, which a protocol has to refuse.
  if shared.as_bytes().iter().all(|b| *b == 0) {
    return Err("crypto: the peer's X25519 key is invalid".to_string());
  }

  Ok(shared.to_bytes())
}

// Sealed boxes, in the format of libsodium's `crypto_box_seal()`: the public
// key of a pair that's made for the one message, the 16-byte authenticator,
// and the data encrypted with XSalsa20.

const SEALED_BOX_EXTRA: usize = 48;

/// The cipher of a box, and the authenticator for its ciphertext. The nonce is
/// the BLAKE2b hash of both public keys, and the key is HSalsa20 of the shared
/// secret. The first 32 bytes of the stream are the key of the authenticator.
fn sealed_box_parts(
  shared: &[u8; 32],
  sender_public: &[u8; 32],
  receiver_public: &[u8; 32],
) -> Result<(salsa20::XSalsa20, poly1305::Poly1305), String> {
  use blake2::digest::{Update, VariableOutput};
  use poly1305::universal_hash::KeyInit as PolyKeyInit;
  use salsa20::cipher::{StreamCipher, consts::U10};

  let mut nonce = [0u8; 24];
  let mut hasher = blake2::Blake2bVar::new(nonce.len()).map_err(|e| crypto_err("sealed_box", e))?;

  hasher.update(sender_public);
  hasher.update(receiver_public);
  hasher
    .finalize_variable(&mut nonce)
    .map_err(|e| crypto_err("sealed_box", e))?;

  let key = salsa20::hsalsa::<U10>(shared.into(), &Default::default());
  let mut cipher = salsa20::XSalsa20::new(&key, &nonce.into());
  let mut mac_key = poly1305::Key::default();

  cipher.apply_keystream(&mut mac_key);

  Ok((cipher, poly1305::Poly1305::new(&mac_key)))
}

fn sealed_box_seal_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use salsa20::cipher::StreamCipher;
  use x25519_dalek::{PublicKey, StaticSecret};

  enforce_arg_count!(ctx, 2);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type_any_of!(ctx, 1, [ArgType::String, ArgType::Bytes]);

  let receiver = PublicKey::from(x25519_raw(&ctx.args[0], false)?);
  let secret = StaticSecret::random_from_rng(OsRng);
  let sender = PublicKey::from(&secret);
  let shared = x25519_shared(&secret, &receiver)?;
  let (mut cipher, mac) = sealed_box_parts(&shared, sender.as_bytes(), receiver.as_bytes())?;
  let mut data = util::bytes_of(&ctx.args[1]);

  cipher.apply_keystream(&mut data);

  let tag = mac.compute_unpadded(&data);
  let mut sealed = Vec::with_capacity(SEALED_BOX_EXTRA + data.len());

  sealed.extend_from_slice(sender.as_bytes());
  sealed.extend_from_slice(&tag);
  sealed.extend_from_slice(&data);

  Ok(ctx.heap().alloc_bytes(sealed))
}

fn sealed_box_open_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use salsa20::cipher::StreamCipher;
  use subtle::ConstantTimeEq;
  use x25519_dalek::{PublicKey, StaticSecret};

  enforce_arg_count!(ctx, 2);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);

  let secret = StaticSecret::from(x25519_raw(&ctx.args[0], true)?);
  let sealed = ctx.args[1].as_bytes();

  if sealed.len() < SEALED_BOX_EXTRA {
    return Err(format!(
      "sealed_box.open(): a sealed box has at least {SEALED_BOX_EXTRA} bytes, got {}",
      sealed.len()
    ));
  }

  let invalid =
    || "sealed_box.open(): the box is damaged or was sealed for another key".to_string();
  let sender: [u8; 32] = sealed[..32].try_into().map_err(|_| invalid())?;
  let receiver = PublicKey::from(&secret);
  let shared = x25519_shared(&secret, &PublicKey::from(sender)).map_err(|_| invalid())?;
  let (mut cipher, mac) = sealed_box_parts(&shared, &sender, receiver.as_bytes())?;
  let mut data = sealed[SEALED_BOX_EXTRA..].to_vec();

  if !bool::from(
    mac
      .compute_unpadded(&data)
      .as_slice()
      .ct_eq(&sealed[32..SEALED_BOX_EXTRA]),
  ) {
    return Err(invalid());
  }

  cipher.apply_keystream(&mut data);

  Ok(ctx.heap().alloc_bytes(data))
}

// Argon2id

fn argon2_hash_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 2, 4);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type_opt!(ctx, 3, ArgType::Bool);

  let password = ctx.args[0].as_str().to_string();
  let salt_bytes = ctx.args[1].as_bytes();
  if salt_bytes.len() < 8 {
    return Err("argon2_hash(): salt must be at least 8 bytes".to_string());
  }

  let mut t_cost: u32 = 3;
  let mut m_cost: u32 = 65536;
  let mut threads: u32 = 4;
  let mut hash_len: usize = 32;
  let mut algorithm = Argon2Algorithm::Argon2id;

  if let Some(opts) = ctx.args.get(2) {
    if !opts.is_nil() {
      if !opts.is_dict() {
        return Err(format!(
          "argon2_hash(): options must be a dict, got {}",
          opts.type_name()
        ));
      }
      for (k, v) in opts.as_dict() {
        if k.is_string() && k.as_str() == "variant" {
          let name = if v.is_string() { v.as_str() } else { "" };
          algorithm = match name {
            "argon2id" => Argon2Algorithm::Argon2id,
            "argon2i" => Argon2Algorithm::Argon2i,
            "argon2d" => Argon2Algorithm::Argon2d,
            _ => {
              return Err(
                "argon2_hash(): variant must be \"argon2id\", \"argon2i\" or \"argon2d\""
                  .to_string(),
              );
            },
          };
          continue;
        }
        if !k.is_string() || !v.is_number() {
          continue;
        }
        match k.as_str() {
          "t_cost" => t_cost = v.as_number() as u32,
          "m_cost" => m_cost = v.as_number() as u32,
          "threads" => threads = v.as_number() as u32,
          "hash_len" => hash_len = v.as_number() as usize,
          _ => {},
        }
      }
    }
  }

  let return_bytes = ctx.args.get(3).map(|v| !v.is_falsey()).unwrap_or(false);

  let params = Argon2Params::new(m_cost, t_cost, threads, Some(hash_len))
    .map_err(|e| crypto_err("invalid argon2 parameters", e))?;
  let argon2 = Argon2::new(algorithm, Argon2Version::V0x13, params);

  // Raw output goes past the 64 bytes the encoded form can hold, for
  // formats such as PuTTY's that derive several keys at once.
  if return_bytes {
    let mut raw = vec![0u8; hash_len];
    argon2
      .hash_password_into(password.as_bytes(), &salt_bytes, &mut raw)
      .map_err(|e| crypto_err("hashing failed", e))?;
    return Ok(ctx.heap().alloc_bytes(raw));
  }

  let salt = SaltString::encode_b64(&salt_bytes).map_err(|e| crypto_err("invalid salt", e))?;
  let hash = argon2
    .hash_password(password.as_bytes(), &salt)
    .map_err(|e| crypto_err("hashing failed", e))?;

  Ok(ctx.heap().alloc_string(hash.to_string()))
}

fn argon2_verify_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::String);

  let encoded = ctx.args[0].as_str();
  let password = ctx.args[1].as_str();

  let parsed = PasswordHash::new(encoded).map_err(|e| crypto_err("invalid encoded hash", e))?;
  let ok = Argon2::default()
    .verify_password(password.as_bytes(), &parsed)
    .is_ok();
  Ok(Value::bool(ok))
}

// bcrypt (backs libs/bcrypt.zu)

fn bcrypt_hash_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Number);

  let password = ctx.args[0].as_str();
  let rounds = ctx.args[1].as_number() as u32;

  let hashed =
    bcrypt::hash(password, rounds).map_err(|e| crypto_err("bcrypt hashing failed", e))?;
  Ok(ctx.heap().alloc_string(hashed))
}

fn bcrypt_verify_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::String);

  let password = ctx.args[0].as_str();
  let known_hash = ctx.args[1].as_str();

  // A malformed or unsupported hash string is a "no match" the same way
  // a plain wrong password is, not a native error surfaced to script
  // code, matching bcrypt.zu's own documented compare() behavior
  // (returns false for a hash that isn't even the right shape).
  let ok = bcrypt::verify(password, known_hash).unwrap_or(false);
  Ok(Value::bool(ok))
}

// HKDF-SHA256

fn hkdf_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);
  enforce_arg_type!(ctx, 3, ArgType::Number);

  let salt = ctx.args[1].as_bytes();
  let info = ctx.args[2].as_bytes();
  let length = ctx.args[3].as_number();

  if length.fract() != 0.0 || length < 1.0 || length > 8160.0 {
    return Err("hkdf(): length must be an integer between 1 and 8160".to_string());
  }

  let mut okm = vec![0u8; length as usize];
  ctx.args[0]
    .with_bytes(|ikm| {
      let hk = Hkdf::<Sha256>::new(Some(&salt), ikm);
      hk.expand(&info, &mut okm)
    })
    .map_err(|_| "hkdf(): requested length is too large for this PRF".to_string())?;
  Ok(ctx.heap().alloc_bytes(okm))
}
