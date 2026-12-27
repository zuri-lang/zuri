//! Natives behind the parts of `crypto` that protocols build their own
//! constructions from: AES in counter mode with a position that carries
//! over between calls, ChaCha20 with either nonce size, a standalone
//! Poly1305, HMAC, a constant-time comparison, ECDSA and ECDH on the
//! three NIST curves with keys given as PEM or as raw bytes, ML-KEM-768,
//! bcrypt_pbkdf, and conversion between PEM and the raw parts of a key.
//!
//! `crypto.rs` registers each of these in `_crypto`.

use std::collections::HashMap;

use aes::{Aes128, Aes192, Aes256};
use ctr::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use der::Decode;
use ecdsa::signature::{Signer, Verifier};
use hmac::{Hmac, Mac};
use ml_kem::kem::{Decapsulate, Encapsulate};
use ml_kem::{EncodedSizeUser, KemCore, MlKem768};
use pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use rand::rngs::OsRng;
use subtle::ConstantTimeEq;

use crate::builtins::enforce::ArgType;
use crate::vm::object::ZuriContext;
use crate::vm::value::Value;
use crate::{enforce_arg_count, enforce_arg_range, enforce_arg_type, enforce_arg_type_any_of};

fn crypto_err(context: &str, e: impl std::fmt::Display) -> String {
  format!("crypto: {}: {}", context, e)
}

/// The bytes of a string or a bytes value.
pub(crate) fn bytes_of(value: &Value) -> Vec<u8> {
  if value.is_string() {
    value.as_str().as_bytes().to_vec()
  } else {
    value.as_bytes()
  }
}

/// A dict with string keys, built from pairs whose values are already
/// Zuri values.
fn make_dict(ctx: &mut ZuriContext, pairs: Vec<(&str, Value)>) -> Value {
  let mut entries = Vec::with_capacity(pairs.len());
  for (key, value) in pairs {
    let key = ctx.heap().alloc_string(key);
    entries.push((key, value));
  }
  ctx.heap().alloc_dict(entries)
}

fn bytes_value(ctx: &mut ZuriContext, data: impl Into<Vec<u8>>) -> Value {
  ctx.heap().alloc_bytes(data)
}

fn string_value(ctx: &mut ZuriContext, text: impl Into<String>) -> Value {
  ctx.heap().alloc_string(text)
}

// AES-CTR

pub const AES_CTR_NAME: &str = "zuri::crypto::aes_ctr";

enum AesCtr {
  K128(ctr::Ctr128BE<Aes128>),
  K192(ctr::Ctr128BE<Aes192>),
  K256(ctr::Ctr128BE<Aes256>),
}

impl AesCtr {
  fn apply(&mut self, buffer: &mut [u8]) {
    match self {
      AesCtr::K128(cipher) => cipher.apply_keystream(buffer),
      AesCtr::K192(cipher) => cipher.apply_keystream(buffer),
      AesCtr::K256(cipher) => cipher.apply_keystream(buffer),
    }
  }
}

/// `aes_ctr_new(key, iv)`: a cipher whose counter starts at `iv` and
/// keeps its position from one `aes_ctr_apply()` call to the next.
pub fn aes_ctr_new_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let iv = ctx.args[1].as_bytes();

  if iv.len() != 16 {
    return Err(format!(
      "aes_ctr(): the counter block must be 16 bytes, got {}",
      iv.len()
    ));
  }

  let cipher = match key.len() {
    16 => AesCtr::K128(ctr::Ctr128BE::<Aes128>::new(
      key.as_slice().into(),
      iv.as_slice().into(),
    )),
    24 => AesCtr::K192(ctr::Ctr128BE::<Aes192>::new(
      key.as_slice().into(),
      iv.as_slice().into(),
    )),
    32 => AesCtr::K256(ctr::Ctr128BE::<Aes256>::new(
      key.as_slice().into(),
      iv.as_slice().into(),
    )),
    other => {
      return Err(format!(
        "aes_ctr(): the key must be 16, 24 or 32 bytes, got {}",
        other
      ));
    },
  };

  Ok(ctx.heap().alloc_ptr(AES_CTR_NAME, cipher))
}

/// `aes_ctr_apply(cipher, data)`: encrypts or decrypts, which are the
/// same operation in counter mode.
pub fn aes_ctr_apply_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::PtrOf(AES_CTR_NAME));
  enforce_arg_type!(ctx, 1, ArgType::Bytes);

  let mut buffer = ctx.args[1].as_bytes();
  {
    let mut ptr = ctx.args[0].as_ptr_cell().borrow_mut();
    let cipher = ptr.downcast_mut::<AesCtr>().unwrap();
    cipher.apply(&mut buffer);
  }

  Ok(bytes_value(ctx, buffer))
}

// ChaCha20 and Poly1305

/// `chacha20_stream(key, nonce, data, counter)`: XORs `data` with the
/// ChaCha20 keystream starting at block `counter`. An 8-byte nonce
/// selects the original construction with a 64-bit counter, which is
/// what chacha20-poly1305@openssh.com uses, and a 12-byte nonce the one
/// in RFC 8439.
pub fn chacha20_stream_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);

  let key = ctx.args[0].as_bytes();
  let nonce = ctx.args[1].as_bytes();
  let mut buffer = ctx.args[2].as_bytes();
  let counter = match ctx.args.get(3) {
    Some(v) if v.is_number() => {
      let n = v.as_number();
      if n < 0.0 || n.fract() != 0.0 {
        return Err("chacha20.stream(): counter must be a whole number of 0 or more".to_string());
      }
      n as u64
    },
    Some(v) if !v.is_nil() => {
      return Err(format!(
        "chacha20.stream(): counter must be a number, got {}",
        v.type_name()
      ));
    },
    _ => 0,
  };

  if key.len() != 32 {
    return Err(format!(
      "chacha20.stream(): the key must be 32 bytes, got {}",
      key.len()
    ));
  }

  match nonce.len() {
    8 => {
      let mut cipher =
        chacha20::ChaCha20Legacy::new(key.as_slice().into(), nonce.as_slice().into());
      cipher
        .try_seek(counter * 64)
        .map_err(|e| crypto_err("chacha20.stream()", e))?;
      cipher
        .try_apply_keystream(&mut buffer)
        .map_err(|e| crypto_err("chacha20.stream()", e))?;
    },
    12 => {
      if counter > u32::MAX as u64 {
        return Err("chacha20.stream(): with a 12-byte nonce the counter is 32 bits".to_string());
      }
      let mut cipher = chacha20::ChaCha20::new(key.as_slice().into(), nonce.as_slice().into());
      cipher
        .try_seek(counter * 64)
        .map_err(|e| crypto_err("chacha20.stream()", e))?;
      cipher
        .try_apply_keystream(&mut buffer)
        .map_err(|e| crypto_err("chacha20.stream()", e))?;
    },
    other => {
      return Err(format!(
        "chacha20.stream(): the nonce must be 8 or 12 bytes, got {}",
        other
      ));
    },
  }

  Ok(bytes_value(ctx, buffer))
}

/// `poly1305(key, data)`: the 16-byte one-time authenticator.
pub fn poly1305_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use poly1305::universal_hash::KeyInit;

  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type_any_of!(ctx, 1, [ArgType::Bytes, ArgType::String]);

  let key = ctx.args[0].as_bytes();
  if key.len() != 32 {
    return Err(format!(
      "poly1305(): the key must be 32 bytes, got {}",
      key.len()
    ));
  }

  let data = bytes_of(&ctx.args[1]);
  let tag = poly1305::Poly1305::new(poly1305::Key::from_slice(&key)).compute_unpadded(&data);

  Ok(bytes_value(ctx, tag.to_vec()))
}

// HMAC

macro_rules! hmac_with {
  ($digest:ty, $key:expr, $data:expr) => {{
    let mut mac =
      <Hmac<$digest> as Mac>::new_from_slice($key).map_err(|e| crypto_err("hmac()", e))?;
    mac.update($data);
    mac.finalize().into_bytes().to_vec()
  }};
}

/// `hmac(algorithm, key, data)`: the raw HMAC.
pub fn hmac_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 3);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type_any_of!(ctx, 1, [ArgType::Bytes, ArgType::String]);
  enforce_arg_type_any_of!(ctx, 2, [ArgType::Bytes, ArgType::String]);

  let algorithm = ctx.args[0].as_str().to_string();
  let key = bytes_of(&ctx.args[1]);
  let data = bytes_of(&ctx.args[2]);

  let out = match algorithm.as_str() {
    "md5" => hmac_with!(md5::Md5, &key, &data),
    "sha1" => hmac_with!(sha1::Sha1, &key, &data),
    "sha256" => hmac_with!(sha2::Sha256, &key, &data),
    "sha384" => hmac_with!(sha2::Sha384, &key, &data),
    "sha512" => hmac_with!(sha2::Sha512, &key, &data),
    other => {
      return Err(format!(
        "hmac(): algorithm must be \"md5\", \"sha1\", \"sha256\", \"sha384\" or \"sha512\", got \"{}\"",
        other
      ));
    },
  };

  Ok(bytes_value(ctx, out))
}

/// `secure_equals(a, b)`: compares in time that depends only on the
/// lengths, never on where the first difference is.
pub fn secure_equals_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::Bytes, ArgType::String]);
  enforce_arg_type_any_of!(ctx, 1, [ArgType::Bytes, ArgType::String]);

  let a = bytes_of(&ctx.args[0]);
  let b = bytes_of(&ctx.args[1]);

  Ok(Value::bool(a.len() == b.len() && bool::from(a.ct_eq(&b))))
}

// Elliptic curves

#[derive(Clone, Copy, PartialEq)]
enum Curve {
  P256,
  P384,
  P521,
}

impl Curve {
  fn from_name(name: &str) -> Result<Curve, String> {
    match name {
      "P-256" => Ok(Curve::P256),
      "P-384" => Ok(Curve::P384),
      "P-521" => Ok(Curve::P521),
      other => Err(format!(
        "the curve must be \"P-256\", \"P-384\" or \"P-521\", got \"{}\"",
        other
      )),
    }
  }

  fn name(self) -> &'static str {
    match self {
      Curve::P256 => "P-256",
      Curve::P384 => "P-384",
      Curve::P521 => "P-521",
    }
  }

  /// The curve a raw private scalar belongs to, from its length.
  fn of_scalar(len: usize) -> Result<Curve, String> {
    match len {
      32 => Ok(Curve::P256),
      48 => Ok(Curve::P384),
      66 => Ok(Curve::P521),
      other => Err(format!(
        "a raw private key must be 32, 48 or 66 bytes for P-256, P-384 or P-521, got {}",
        other
      )),
    }
  }

  /// The curve an SEC1 point belongs to, from its length.
  fn of_point(len: usize) -> Result<Curve, String> {
    match len {
      65 | 33 => Ok(Curve::P256),
      97 | 49 => Ok(Curve::P384),
      133 | 67 => Ok(Curve::P521),
      other => Err(format!(
        "a raw public key must be an SEC1 point on P-256, P-384 or P-521, got {} bytes",
        other
      )),
    }
  }

  fn oid(self) -> der::asn1::ObjectIdentifier {
    match self {
      Curve::P256 => der::asn1::ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7"),
      Curve::P384 => der::asn1::ObjectIdentifier::new_unwrap("1.3.132.0.34"),
      Curve::P521 => der::asn1::ObjectIdentifier::new_unwrap("1.3.132.0.35"),
    }
  }

  fn of_oid(oid: &der::asn1::ObjectIdentifier) -> Option<Curve> {
    [Curve::P256, Curve::P384, Curve::P521]
      .into_iter()
      .find(|curve| curve.oid() == *oid)
  }
}

/// The parts of an EC key: the scalar when it is private, and always the
/// uncompressed SEC1 point.
struct EcParts {
  curve: Curve,
  scalar: Option<Vec<u8>>,
  point: Vec<u8>,
}

macro_rules! ec_secret_parts {
  ($krate:ident, $curve:expr, $secret:expr) => {{
    use $krate::elliptic_curve::sec1::ToEncodedPoint;
    let secret: $krate::SecretKey = $secret;
    let point = secret
      .public_key()
      .to_encoded_point(false)
      .as_bytes()
      .to_vec();
    EcParts {
      curve: $curve,
      scalar: Some(secret.to_bytes().to_vec()),
      point,
    }
  }};
}

fn ec_generate(curve: Curve) -> EcParts {
  match curve {
    Curve::P256 => ec_secret_parts!(p256, curve, p256::SecretKey::random(&mut OsRng)),
    Curve::P384 => ec_secret_parts!(p384, curve, p384::SecretKey::random(&mut OsRng)),
    Curve::P521 => ec_secret_parts!(p521, curve, p521::SecretKey::random(&mut OsRng)),
  }
}

/// The NIST curve that explicit EC parameters spell out, as some
/// OpenSSL builds write them instead of naming the curve. A curve is
/// only recognised when both its generator and its order appear in the
/// parameters, so a look-alike curve with other values is refused.
fn curve_of_explicit(params: &[u8]) -> Option<Curve> {
  use p256::elliptic_curve::Curve as _;
  use p256::elliptic_curve::bigint::Encoding;
  use p256::elliptic_curve::sec1::ToEncodedPoint;

  fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|window| window == needle)
  }

  fn significant(bytes: &[u8]) -> Vec<u8> {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    bytes[start..].to_vec()
  }

  let candidates = [
    (
      Curve::P256,
      p256::AffinePoint::GENERATOR
        .to_encoded_point(false)
        .as_bytes()
        .to_vec(),
      significant(&p256::NistP256::ORDER.to_be_bytes()),
    ),
    (
      Curve::P384,
      p384::AffinePoint::GENERATOR
        .to_encoded_point(false)
        .as_bytes()
        .to_vec(),
      significant(&p384::NistP384::ORDER.to_be_bytes()),
    ),
    (
      Curve::P521,
      p521::AffinePoint::GENERATOR
        .to_encoded_point(false)
        .as_bytes()
        .to_vec(),
      significant(&p521::NistP521::ORDER.to_be_bytes()),
    ),
  ];

  candidates
    .into_iter()
    .find(|(_, generator, order)| contains(params, generator) && contains(params, order))
    .map(|(curve, _, _)| curve)
}

/// The private key of a SEC1 `ECPrivateKey` on a known curve, with any
/// leading zeros the writer left off put back.
fn ec_from_sec1_scalar(curve: Curve, scalar: &[u8]) -> Result<EcParts, String> {
  let width = match curve {
    Curve::P256 => 32,
    Curve::P384 => 48,
    Curve::P521 => 66,
  };
  let mut padded = vec![0u8; width.max(scalar.len()) - scalar.len()];
  padded.extend_from_slice(scalar);
  ec_from_scalar(&padded)
}

fn ec_from_scalar(scalar: &[u8]) -> Result<EcParts, String> {
  let curve = Curve::of_scalar(scalar.len())?;
  let invalid = |e: p256::elliptic_curve::Error| crypto_err("invalid private key", e);
  Ok(match curve {
    Curve::P256 => ec_secret_parts!(
      p256,
      curve,
      p256::SecretKey::from_slice(scalar).map_err(invalid)?
    ),
    Curve::P384 => ec_secret_parts!(
      p384,
      curve,
      p384::SecretKey::from_slice(scalar).map_err(invalid)?
    ),
    Curve::P521 => ec_secret_parts!(
      p521,
      curve,
      p521::SecretKey::from_slice(scalar).map_err(invalid)?
    ),
  })
}

/// Checks that a point is on its curve, and returns it uncompressed.
fn ec_from_point(point: &[u8]) -> Result<EcParts, String> {
  let curve = Curve::of_point(point.len())?;
  let invalid = |e: p256::elliptic_curve::Error| crypto_err("invalid public key", e);
  macro_rules! uncompressed {
    ($krate:ident) => {{
      use $krate::elliptic_curve::sec1::ToEncodedPoint;
      $krate::PublicKey::from_sec1_bytes(point)
        .map_err(invalid)?
        .to_encoded_point(false)
        .as_bytes()
        .to_vec()
    }};
  }
  let point = match curve {
    Curve::P256 => uncompressed!(p256),
    Curve::P384 => uncompressed!(p384),
    Curve::P521 => uncompressed!(p521),
  };
  Ok(EcParts {
    curve,
    scalar: None,
    point,
  })
}

fn ec_private_pem(parts: &EcParts) -> Result<String, String> {
  let scalar = parts.scalar.as_ref().ok_or("not a private key")?;
  let encode = |e: pkcs8::Error| crypto_err("could not encode private key", e);
  let invalid = |e: p256::elliptic_curve::Error| crypto_err("invalid private key", e);
  Ok(match parts.curve {
    Curve::P256 => p256::SecretKey::from_slice(scalar)
      .map_err(invalid)?
      .to_pkcs8_pem(LineEnding::LF)
      .map_err(encode)?
      .to_string(),
    Curve::P384 => p384::SecretKey::from_slice(scalar)
      .map_err(invalid)?
      .to_pkcs8_pem(LineEnding::LF)
      .map_err(encode)?
      .to_string(),
    Curve::P521 => p521::SecretKey::from_slice(scalar)
      .map_err(invalid)?
      .to_pkcs8_pem(LineEnding::LF)
      .map_err(encode)?
      .to_string(),
  })
}

fn ec_public_pem(parts: &EcParts) -> Result<String, String> {
  let encode = |e: pkcs8::spki::Error| crypto_err("could not encode public key", e);
  let invalid = |e: p256::elliptic_curve::Error| crypto_err("invalid public key", e);
  Ok(match parts.curve {
    Curve::P256 => p256::PublicKey::from_sec1_bytes(&parts.point)
      .map_err(invalid)?
      .to_public_key_pem(LineEnding::LF)
      .map_err(encode)?,
    Curve::P384 => p384::PublicKey::from_sec1_bytes(&parts.point)
      .map_err(invalid)?
      .to_public_key_pem(LineEnding::LF)
      .map_err(encode)?,
    Curve::P521 => p521::PublicKey::from_sec1_bytes(&parts.point)
      .map_err(invalid)?
      .to_public_key_pem(LineEnding::LF)
      .map_err(encode)?,
  })
}

/// An EC key from a PEM string (PKCS#8, SEC1 or SPKI) or from raw bytes,
/// which are a scalar for a private key and an SEC1 point for a public one.
fn ec_key_arg(value: &Value, private: bool) -> Result<EcParts, String> {
  if value.is_bytes() {
    let raw = value.as_bytes();
    return if private {
      ec_from_scalar(&raw)
    } else {
      ec_from_point(&raw)
    };
  }

  match parse_pem(value.as_str(), None)? {
    KeyParts::Ec(parts) => {
      if private && parts.scalar.is_none() {
        Err("expected a private key, got a public one".to_string())
      } else {
        Ok(parts)
      }
    },
    _ => Err("expected an ECDSA key on P-256, P-384 or P-521".to_string()),
  }
}

/// `ecdsa_generate(curve)`: a key pair, as PEM and as raw bytes.
pub fn ecdsa_generate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::String);

  let curve =
    Curve::from_name(ctx.args[0].as_str()).map_err(|e| format!("ecdsa.generate(): {}", e))?;
  let parts = ec_generate(curve);
  let private_pem = ec_private_pem(&parts)?;
  let public_pem = ec_public_pem(&parts)?;

  let private_pem = string_value(ctx, private_pem);
  let public_pem = string_value(ctx, public_pem);
  let private_key = bytes_value(ctx, parts.scalar.clone().unwrap_or_default());
  let public_key = bytes_value(ctx, parts.point.clone());
  let curve = string_value(ctx, parts.curve.name());

  Ok(make_dict(
    ctx,
    vec![
      ("private_pem", private_pem),
      ("public_pem", public_pem),
      ("private_key", private_key),
      ("public_key", public_key),
      ("curve", curve),
    ],
  ))
}

fn signature_format(ctx: &ZuriContext, idx: usize) -> Result<bool, String> {
  match ctx.args.get(idx) {
    None => Ok(false),
    Some(v) if v.is_nil() => Ok(false),
    Some(v) if v.is_string() && v.as_str() == "der" => Ok(false),
    Some(v) if v.is_string() && v.as_str() == "raw" => Ok(true),
    Some(_) => Err(format!(
      "{}(): the signature format must be \"der\" or \"raw\"",
      ctx.name
    )),
  }
}

/// `ecdsa_sign(key, message, format)`: signs with the digest that goes
/// with the key's curve: SHA-256 for P-256, SHA-384 for P-384 and SHA-512
/// for P-521. `format` is `"der"` (the default) or `"raw"`, the two
/// integers side by side at the curve's width.
pub fn ecdsa_sign_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 2, 3);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  let raw = signature_format(ctx, 2)?;

  let parts = ec_key_arg(&ctx.args[0], true).map_err(|e| format!("ecdsa.sign(): {}", e))?;
  let scalar = parts.scalar.unwrap();
  let message = ctx.args[1].as_bytes();
  let invalid = |e: ecdsa::Error| crypto_err("invalid private key", e);

  let signature = match parts.curve {
    Curve::P256 => {
      let key = p256::ecdsa::SigningKey::from_slice(&scalar).map_err(invalid)?;
      let signature: p256::ecdsa::Signature = key.sign(&message);
      if raw {
        signature.to_bytes().to_vec()
      } else {
        signature.to_der().as_bytes().to_vec()
      }
    },
    Curve::P384 => {
      let key = p384::ecdsa::SigningKey::from_slice(&scalar).map_err(invalid)?;
      let signature: p384::ecdsa::Signature = key.sign(&message);
      if raw {
        signature.to_bytes().to_vec()
      } else {
        signature.to_der().as_bytes().to_vec()
      }
    },
    Curve::P521 => {
      let key = p521::ecdsa::SigningKey::from_slice(&scalar).map_err(invalid)?;
      let signature: p521::ecdsa::Signature = key.sign(&message);
      if raw {
        signature.to_bytes().to_vec()
      } else {
        signature.to_der().as_bytes().to_vec()
      }
    },
  };

  Ok(bytes_value(ctx, signature))
}

/// `ecdsa_verify(key, message, signature, format)`.
pub fn ecdsa_verify_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Bytes);
  let raw = signature_format(ctx, 3)?;

  let parts = ec_key_arg(&ctx.args[0], false).map_err(|e| format!("ecdsa.verify(): {}", e))?;
  let message = ctx.args[1].as_bytes();
  let signature = ctx.args[2].as_bytes();
  let invalid = |e: ecdsa::Error| crypto_err("invalid public key", e);

  macro_rules! check {
    ($krate:ident) => {{
      let key = $krate::ecdsa::VerifyingKey::from_sec1_bytes(&parts.point).map_err(invalid)?;
      let parsed = if raw {
        $krate::ecdsa::Signature::from_slice(&signature)
      } else {
        $krate::ecdsa::Signature::from_der(&signature)
      };
      parsed
        .map(|sig| key.verify(&message, &sig).is_ok())
        .unwrap_or(false)
    }};
  }

  let ok = match parts.curve {
    Curve::P256 => check!(p256),
    Curve::P384 => check!(p384),
    Curve::P521 => check!(p521),
  };

  Ok(Value::bool(ok))
}

/// `ecdh_generate(curve)`: an ephemeral key pair as raw bytes.
pub fn ecdh_generate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::String);

  let curve =
    Curve::from_name(ctx.args[0].as_str()).map_err(|e| format!("ecdh.generate(): {}", e))?;
  let parts = ec_generate(curve);

  let private_key = bytes_value(ctx, parts.scalar.unwrap_or_default());
  let public_key = bytes_value(ctx, parts.point);
  let curve = string_value(ctx, curve.name());

  Ok(make_dict(
    ctx,
    vec![
      ("private_key", private_key),
      ("public_key", public_key),
      ("curve", curve),
    ],
  ))
}

/// `ecdh_exchange(private, peer)`: the shared secret, which is the
/// x-coordinate of the shared point at the curve's width. The peer's
/// point is checked to be on the curve first.
pub fn ecdh_exchange_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::String, ArgType::Bytes]);
  enforce_arg_type_any_of!(ctx, 1, [ArgType::String, ArgType::Bytes]);

  let ours = ec_key_arg(&ctx.args[0], true).map_err(|e| format!("ecdh.exchange(): {}", e))?;
  let theirs = ec_key_arg(&ctx.args[1], false).map_err(|e| format!("ecdh.exchange(): {}", e))?;

  if ours.curve != theirs.curve {
    return Err(format!(
      "ecdh.exchange(): the keys are on different curves, {} and {}",
      ours.curve.name(),
      theirs.curve.name()
    ));
  }

  let scalar = ours.scalar.unwrap();
  let invalid = |e: p256::elliptic_curve::Error| crypto_err("invalid key", e);

  macro_rules! exchange {
    ($krate:ident) => {{
      let secret = $krate::SecretKey::from_slice(&scalar).map_err(invalid)?;
      let public = $krate::PublicKey::from_sec1_bytes(&theirs.point).map_err(invalid)?;
      $krate::ecdh::diffie_hellman(secret.to_nonzero_scalar(), public.as_affine())
        .raw_secret_bytes()
        .to_vec()
    }};
  }

  let shared = match ours.curve {
    Curve::P256 => exchange!(p256),
    Curve::P384 => exchange!(p384),
    Curve::P521 => exchange!(p521),
  };

  Ok(bytes_value(ctx, shared))
}

// ML-KEM-768

type Kem = MlKem768;

/// `mlkem768_generate()`: a decapsulation (private) key of 2400 bytes and
/// an encapsulation (public) key of 1184.
pub fn mlkem768_generate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 0);

  let (decapsulation, encapsulation) = Kem::generate(&mut OsRng);
  let private_key = bytes_value(ctx, decapsulation.as_bytes().to_vec());
  let public_key = bytes_value(ctx, encapsulation.as_bytes().to_vec());

  Ok(make_dict(
    ctx,
    vec![("private_key", private_key), ("public_key", public_key)],
  ))
}

/// `mlkem768_encapsulate(public)`: a 1088-byte ciphertext and the 32-byte
/// shared key it carries.
pub fn mlkem768_encapsulate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);

  let raw = ctx.args[0].as_bytes();
  let encoded = ml_kem::Encoded::<<Kem as KemCore>::EncapsulationKey>::try_from(raw.as_slice())
    .map_err(|_| {
      format!(
        "mlkem768.encapsulate(): the public key must be 1184 bytes, got {}",
        raw.len()
      )
    })?;
  let key = <Kem as KemCore>::EncapsulationKey::from_bytes(&encoded);
  let (ciphertext, shared) = key
    .encapsulate(&mut OsRng)
    .map_err(|_| "mlkem768.encapsulate(): encapsulation failed".to_string())?;

  let ciphertext = bytes_value(ctx, ciphertext.to_vec());
  let shared_key = bytes_value(ctx, shared.to_vec());

  Ok(make_dict(
    ctx,
    vec![("ciphertext", ciphertext), ("shared_key", shared_key)],
  ))
}

/// `mlkem768_decapsulate(private, ciphertext)`: the 32-byte shared key.
pub fn mlkem768_decapsulate_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::Bytes);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);

  let raw = ctx.args[0].as_bytes();
  let encoded = ml_kem::Encoded::<<Kem as KemCore>::DecapsulationKey>::try_from(raw.as_slice())
    .map_err(|_| {
      format!(
        "mlkem768.decapsulate(): the private key must be 2400 bytes, got {}",
        raw.len()
      )
    })?;
  let key = <Kem as KemCore>::DecapsulationKey::from_bytes(&encoded);

  let raw_ciphertext = ctx.args[1].as_bytes();
  let ciphertext =
    ml_kem::Ciphertext::<Kem>::try_from(raw_ciphertext.as_slice()).map_err(|_| {
      format!(
        "mlkem768.decapsulate(): the ciphertext must be 1088 bytes, got {}",
        raw_ciphertext.len()
      )
    })?;
  let shared = key
    .decapsulate(&ciphertext)
    .map_err(|_| "mlkem768.decapsulate(): decapsulation failed".to_string())?;

  Ok(bytes_value(ctx, shared.to_vec()))
}

// bcrypt_pbkdf

/// `bcrypt_pbkdf(password, salt, rounds, length)`: the key derivation
/// OpenSSH uses for passphrase-protected keys.
pub fn bcrypt_pbkdf_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 4);
  enforce_arg_type_any_of!(ctx, 0, [ArgType::Bytes, ArgType::String]);
  enforce_arg_type!(ctx, 1, ArgType::Bytes);
  enforce_arg_type!(ctx, 2, ArgType::Number);
  enforce_arg_type!(ctx, 3, ArgType::Number);

  let password = bytes_of(&ctx.args[0]);
  let salt = ctx.args[1].as_bytes();
  let rounds = ctx.args[2].as_number();
  let length = ctx.args[3].as_number();

  if rounds < 1.0 || rounds.fract() != 0.0 || rounds > u32::MAX as f64 {
    return Err("bcrypt_pbkdf(): rounds must be a whole number of 1 or more".to_string());
  }
  if length < 1.0 || length.fract() != 0.0 || length > 1024.0 {
    return Err("bcrypt_pbkdf(): length must be a whole number from 1 to 1024".to_string());
  }

  let mut output = vec![0u8; length as usize];
  bcrypt_pbkdf::bcrypt_pbkdf(&password, &salt, rounds as u32, &mut output)
    .map_err(|e| crypto_err("bcrypt_pbkdf()", e))?;

  Ok(bytes_value(ctx, output))
}

// Keys as PEM and as parts

enum KeyParts {
  Rsa {
    n: Vec<u8>,
    e: Vec<u8>,
    private: Option<RsaPrivateParts>,
  },
  Ec(EcParts),
  Ed25519 {
    seed: Option<Vec<u8>>,
    public: Vec<u8>,
  },
  X25519 {
    secret: Option<Vec<u8>>,
    public: Vec<u8>,
  },
}

struct RsaPrivateParts {
  d: Vec<u8>,
  p: Vec<u8>,
  q: Vec<u8>,
  iqmp: Vec<u8>,
}

const OID_RSA: &str = "1.2.840.113549.1.1.1";
const OID_EC: &str = "1.2.840.10045.2.1";
const OID_ED25519: &str = "1.3.101.112";
const OID_X25519: &str = "1.3.101.110";

fn rsa_private_parts(key: &rsa::RsaPrivateKey) -> Result<KeyParts, String> {
  use rsa::traits::{PrivateKeyParts, PublicKeyParts};

  let primes = key.primes();
  if primes.len() != 2 {
    return Err("RSA keys with more than two primes are not supported".to_string());
  }
  let iqmp = key
    .crt_coefficient()
    .ok_or("the RSA key has no CRT coefficient")?;

  Ok(KeyParts::Rsa {
    n: key.n().to_bytes_be(),
    e: key.e().to_bytes_be(),
    private: Some(RsaPrivateParts {
      d: key.d().to_bytes_be(),
      p: primes[0].to_bytes_be(),
      q: primes[1].to_bytes_be(),
      iqmp: iqmp.to_bytes_be(),
    }),
  })
}

fn rsa_public_parts(key: &rsa::RsaPublicKey) -> KeyParts {
  use rsa::traits::PublicKeyParts;

  KeyParts::Rsa {
    n: key.n().to_bytes_be(),
    e: key.e().to_bytes_be(),
    private: None,
  }
}

/// A PKCS#8 `PrivateKeyInfo`, in DER, read into its parts.
fn parse_pkcs8(der_bytes: &[u8]) -> Result<KeyParts, String> {
  let info = pkcs8::PrivateKeyInfo::from_der(der_bytes)
    .map_err(|e| crypto_err("invalid PKCS#8 private key", e))?;
  let oid = info.algorithm.oid.to_string();

  match oid.as_str() {
    OID_RSA => {
      let key = rsa::RsaPrivateKey::from_pkcs8_der(der_bytes)
        .map_err(|e| crypto_err("invalid RSA private key", e))?;
      rsa_private_parts(&key)
    },
    OID_EC => {
      let curve_oid = match info.algorithm.parameters_oid() {
        Ok(oid) => oid,
        Err(_) => {
          use der::Encode;
          let params = info
            .algorithm
            .parameters
            .and_then(|any| any.to_der().ok())
            .ok_or("the EC key has no curve parameters")?;
          let curve =
            curve_of_explicit(&params).ok_or("the EC key is on a curve that is not supported")?;
          let inner = sec1::EcPrivateKey::from_der(info.private_key)
            .map_err(|e| crypto_err("invalid EC private key", e))?;
          return Ok(KeyParts::Ec(ec_from_sec1_scalar(curve, inner.private_key)?));
        },
      };
      let curve = Curve::of_oid(&curve_oid)
        .ok_or_else(|| format!("the EC key is on an unsupported curve ({})", curve_oid))?;
      let invalid = |e: pkcs8::Error| crypto_err("invalid EC private key", e);
      Ok(KeyParts::Ec(match curve {
        Curve::P256 => ec_secret_parts!(
          p256,
          curve,
          p256::SecretKey::from_pkcs8_der(der_bytes).map_err(invalid)?
        ),
        Curve::P384 => ec_secret_parts!(
          p384,
          curve,
          p384::SecretKey::from_pkcs8_der(der_bytes).map_err(invalid)?
        ),
        Curve::P521 => ec_secret_parts!(
          p521,
          curve,
          p521::SecretKey::from_pkcs8_der(der_bytes).map_err(invalid)?
        ),
      }))
    },
    OID_ED25519 => {
      let key = ed25519_dalek::SigningKey::from_pkcs8_der(der_bytes)
        .map_err(|e| crypto_err("invalid Ed25519 private key", e))?;
      Ok(KeyParts::Ed25519 {
        seed: Some(key.to_bytes().to_vec()),
        public: key.verifying_key().to_bytes().to_vec(),
      })
    },
    OID_X25519 => {
      // The private key is an OCTET STRING holding another OCTET STRING.
      let inner = der::asn1::OctetStringRef::from_der(info.private_key)
        .map_err(|e| crypto_err("invalid X25519 private key", e))?;
      let raw: [u8; 32] = inner
        .as_bytes()
        .try_into()
        .map_err(|_| "invalid X25519 private key length".to_string())?;
      let secret = x25519_dalek::StaticSecret::from(raw);
      let public = x25519_dalek::PublicKey::from(&secret);
      Ok(KeyParts::X25519 {
        secret: Some(raw.to_vec()),
        public: public.as_bytes().to_vec(),
      })
    },
    other => Err(format!("unsupported private key algorithm {}", other)),
  }
}

/// A `SubjectPublicKeyInfo`, in DER, read into its parts.
fn parse_spki(der_bytes: &[u8]) -> Result<KeyParts, String> {
  let info = pkcs8::spki::SubjectPublicKeyInfoRef::from_der(der_bytes)
    .map_err(|e| crypto_err("invalid public key", e))?;
  let oid = info.algorithm.oid.to_string();
  let raw = info.subject_public_key.raw_bytes().to_vec();

  match oid.as_str() {
    OID_RSA => {
      let key = rsa::RsaPublicKey::from_public_key_der(der_bytes)
        .map_err(|e| crypto_err("invalid RSA public key", e))?;
      Ok(rsa_public_parts(&key))
    },
    OID_EC => Ok(KeyParts::Ec(ec_from_point(&raw)?)),
    OID_ED25519 => {
      if raw.len() != 32 {
        return Err("invalid Ed25519 public key length".to_string());
      }
      Ok(KeyParts::Ed25519 {
        seed: None,
        public: raw,
      })
    },
    OID_X25519 => {
      if raw.len() != 32 {
        return Err("invalid X25519 public key length".to_string());
      }
      Ok(KeyParts::X25519 {
        secret: None,
        public: raw,
      })
    },
    other => Err(format!("unsupported public key algorithm {}", other)),
  }
}

/// Any key in a PEM block that OpenSSL or OpenSSH writes, other than
/// OpenSSH's own private key format: PKCS#8 (plain or encrypted), PKCS#1,
/// SEC1 and SPKI.
fn parse_pem(pem: &str, passphrase: Option<&[u8]>) -> Result<KeyParts, String> {
  let (label, body) =
    der::pem::decode_vec(pem.trim().as_bytes()).map_err(|e| crypto_err("malformed PEM", e))?;

  match label {
    "PRIVATE KEY" => parse_pkcs8(&body),
    "ENCRYPTED PRIVATE KEY" => {
      let passphrase = passphrase.ok_or("the key is encrypted and no passphrase was given")?;
      let info = pkcs8::EncryptedPrivateKeyInfo::from_der(&body)
        .map_err(|e| crypto_err("invalid encrypted private key", e))?;
      let document = info
        .decrypt(passphrase)
        .map_err(|_| "the passphrase is wrong, or the key is damaged".to_string())?;
      parse_pkcs8(document.as_bytes())
    },
    "RSA PRIVATE KEY" => {
      use pkcs1::DecodeRsaPrivateKey;
      let key = rsa::RsaPrivateKey::from_pkcs1_der(&body)
        .map_err(|e| crypto_err("invalid RSA private key", e))?;
      rsa_private_parts(&key)
    },
    "RSA PUBLIC KEY" => {
      use pkcs1::DecodeRsaPublicKey;
      let key = rsa::RsaPublicKey::from_pkcs1_der(&body)
        .map_err(|e| crypto_err("invalid RSA public key", e))?;
      Ok(rsa_public_parts(&key))
    },
    "EC PRIVATE KEY" => {
      let key =
        sec1::EcPrivateKey::from_der(&body).map_err(|e| crypto_err("invalid EC private key", e))?;
      let curve = match key.parameters.and_then(|p| p.named_curve()) {
        Some(oid) => Curve::of_oid(&oid)
          .ok_or_else(|| format!("the EC key is on an unsupported curve ({})", oid))?,
        None => {
          use der::Encode;
          let params = key
            .parameters
            .and_then(|p| p.to_der().ok())
            .ok_or("the EC key names no curve")?;
          curve_of_explicit(&params).ok_or("the EC key is on a curve that is not supported")?
        },
      };
      // SEC1 allows a scalar written without its leading zeros.
      Ok(KeyParts::Ec(ec_from_sec1_scalar(curve, key.private_key)?))
    },
    "PUBLIC KEY" => parse_spki(&body),
    other => Err(format!("a PEM block labelled \"{}\" is not a key", other)),
  }
}

fn key_parts_value(ctx: &mut ZuriContext, parts: KeyParts) -> Value {
  let mut pairs: Vec<(&str, Value)> = Vec::new();

  match parts {
    KeyParts::Rsa { n, e, private } => {
      pairs.push(("type", string_value(ctx, "rsa")));
      pairs.push(("private", Value::bool(private.is_some())));
      pairs.push(("n", bytes_value(ctx, n)));
      pairs.push(("e", bytes_value(ctx, e)));
      if let Some(private) = private {
        pairs.push(("d", bytes_value(ctx, private.d)));
        pairs.push(("p", bytes_value(ctx, private.p)));
        pairs.push(("q", bytes_value(ctx, private.q)));
        pairs.push(("iqmp", bytes_value(ctx, private.iqmp)));
      }
    },
    KeyParts::Ec(parts) => {
      pairs.push(("type", string_value(ctx, "ecdsa")));
      pairs.push(("private", Value::bool(parts.scalar.is_some())));
      pairs.push(("curve", string_value(ctx, parts.curve.name())));
      pairs.push(("public_key", bytes_value(ctx, parts.point)));
      if let Some(scalar) = parts.scalar {
        pairs.push(("private_key", bytes_value(ctx, scalar)));
      }
    },
    KeyParts::Ed25519 { seed, public } => {
      pairs.push(("type", string_value(ctx, "ed25519")));
      pairs.push(("private", Value::bool(seed.is_some())));
      pairs.push(("public_key", bytes_value(ctx, public)));
      if let Some(seed) = seed {
        pairs.push(("private_key", bytes_value(ctx, seed)));
      }
    },
    KeyParts::X25519 { secret, public } => {
      pairs.push(("type", string_value(ctx, "x25519")));
      pairs.push(("private", Value::bool(secret.is_some())));
      pairs.push(("public_key", bytes_value(ctx, public)));
      if let Some(secret) = secret {
        pairs.push(("private_key", bytes_value(ctx, secret)));
      }
    },
  }

  make_dict(ctx, pairs)
}

/// `key_from_pem(pem, passphrase)`: the parts of a key, as raw bytes in a
/// dict whose `type` is `rsa`, `ecdsa`, `ed25519` or `x25519`.
pub fn key_from_pem_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 1, 2);
  enforce_arg_type!(ctx, 0, ArgType::String);

  let passphrase = match ctx.args.get(1) {
    Some(v) if v.is_string() || v.is_bytes() => Some(bytes_of(v)),
    Some(v) if !v.is_nil() => {
      return Err(format!(
        "key_from_pem(): the passphrase must be a string or bytes, got {}",
        v.type_name()
      ));
    },
    _ => None,
  };

  let parts = parse_pem(ctx.args[0].as_str(), passphrase.as_deref())
    .map_err(|e| format!("key_from_pem(): {}", e))?;

  Ok(key_parts_value(ctx, parts))
}

fn dict_bytes(fields: &HashMap<String, Value>, name: &str) -> Result<Vec<u8>, String> {
  match fields.get(name) {
    Some(v) if v.is_bytes() => Ok(v.as_bytes()),
    Some(v) => Err(format!("`{}` must be bytes, got {}", name, v.type_name())),
    None => Err(format!("`{}` is missing", name)),
  }
}

/// `key_to_pem(parts, private, passphrase)`: writes a key given as parts
/// in the shape `key_from_pem()` returns: PKCS#8 for a private key,
/// encrypted with PBES2 when a passphrase is given, and SPKI for a public
/// one.
pub fn key_to_pem_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  use rsa::BigUint;

  enforce_arg_range!(ctx, 2, 3);
  enforce_arg_type!(ctx, 0, ArgType::Dict);
  enforce_arg_type!(ctx, 1, ArgType::Bool);

  let mut fields = HashMap::new();
  for (key, value) in ctx.args[0].as_dict() {
    if key.is_string() {
      fields.insert(key.as_str().to_string(), value);
    }
  }
  let private = ctx.args[1].as_bool();
  let passphrase = match ctx.args.get(2) {
    Some(v) if v.is_string() || v.is_bytes() => Some(bytes_of(v)),
    _ => None,
  };

  let kind = match fields.get("type") {
    Some(v) if v.is_string() => v.as_str().to_string(),
    _ => return Err("key_to_pem(): the parts need a `type`".to_string()),
  };

  let fail = |e: String| format!("key_to_pem(): {}", e);
  let encode_private = |document: pkcs8::SecretDocument| -> Result<String, String> {
    match &passphrase {
      Some(passphrase) => {
        let info = pkcs8::PrivateKeyInfo::from_der(document.as_bytes())
          .map_err(|e| crypto_err("could not encode private key", e))?;
        info
          .encrypt(OsRng, passphrase)
          .map_err(|e| crypto_err("could not encrypt private key", e))?
          .to_pem("ENCRYPTED PRIVATE KEY", LineEnding::LF)
          .map(|pem| pem.to_string())
          .map_err(|e| crypto_err("could not encode private key", e))
      },
      None => document
        .to_pem("PRIVATE KEY", LineEnding::LF)
        .map(|pem| pem.to_string())
        .map_err(|e| crypto_err("could not encode private key", e)),
    }
  };

  let pem = match kind.as_str() {
    "rsa" => {
      let n = BigUint::from_bytes_be(&dict_bytes(&fields, "n").map_err(fail)?);
      let e = BigUint::from_bytes_be(&dict_bytes(&fields, "e").map_err(fail)?);
      if private {
        let d = BigUint::from_bytes_be(&dict_bytes(&fields, "d").map_err(fail)?);
        let p = BigUint::from_bytes_be(&dict_bytes(&fields, "p").map_err(fail)?);
        let q = BigUint::from_bytes_be(&dict_bytes(&fields, "q").map_err(fail)?);
        let key = rsa::RsaPrivateKey::from_components(n, e, d, vec![p, q])
          .map_err(|e| fail(crypto_err("invalid RSA key", e)))?;
        let document = key
          .to_pkcs8_der()
          .map_err(|e| fail(crypto_err("could not encode private key", e)))?;
        encode_private(document).map_err(fail)?
      } else {
        rsa::RsaPublicKey::new(n, e)
          .map_err(|e| fail(crypto_err("invalid RSA key", e)))?
          .to_public_key_pem(LineEnding::LF)
          .map_err(|e| fail(crypto_err("could not encode public key", e)))?
      }
    },
    "ecdsa" => {
      if private {
        let parts =
          ec_from_scalar(&dict_bytes(&fields, "private_key").map_err(fail)?).map_err(fail)?;
        let pem = ec_private_pem(&parts).map_err(fail)?;
        if passphrase.is_some() {
          let (_, body) = der::pem::decode_vec(pem.as_bytes())
            .map_err(|e| fail(crypto_err("could not encode private key", e)))?;
          let document = pkcs8::SecretDocument::try_from(body.as_slice())
            .map_err(|e| fail(crypto_err("could not encode private key", e)))?;
          encode_private(document).map_err(fail)?
        } else {
          pem
        }
      } else {
        let parts =
          ec_from_point(&dict_bytes(&fields, "public_key").map_err(fail)?).map_err(fail)?;
        ec_public_pem(&parts).map_err(fail)?
      }
    },
    "ed25519" => {
      if private {
        let seed = dict_bytes(&fields, "private_key").map_err(fail)?;
        let seed: [u8; 32] = seed
          .get(..32)
          .and_then(|s| s.try_into().ok())
          .ok_or_else(|| fail("an Ed25519 private key is 32 bytes".to_string()))?;
        let key = ed25519_dalek::SigningKey::from_bytes(&seed);
        let document = key
          .to_pkcs8_der()
          .map_err(|e| fail(crypto_err("could not encode private key", e)))?;
        encode_private(document).map_err(fail)?
      } else {
        let public = dict_bytes(&fields, "public_key").map_err(fail)?;
        let public: [u8; 32] = public
          .as_slice()
          .try_into()
          .map_err(|_| fail("an Ed25519 public key is 32 bytes".to_string()))?;
        ed25519_dalek::VerifyingKey::from_bytes(&public)
          .map_err(|e| fail(crypto_err("invalid Ed25519 public key", e)))?
          .to_public_key_pem(LineEnding::LF)
          .map_err(|e| fail(crypto_err("could not encode public key", e)))?
      }
    },
    "x25519" => {
      use super::crypto::x25519_der;
      if private {
        let secret = dict_bytes(&fields, "private_key").map_err(fail)?;
        let secret: [u8; 32] = secret
          .as_slice()
          .try_into()
          .map_err(|_| fail("an X25519 private key is 32 bytes".to_string()))?;
        let body = x25519_der::priv_to_der(&secret);
        if passphrase.is_some() {
          let document = pkcs8::SecretDocument::try_from(body.as_slice())
            .map_err(|e| fail(crypto_err("could not encode private key", e)))?;
          encode_private(document).map_err(fail)?
        } else {
          x25519_der::pem_encode("PRIVATE KEY", &body)
        }
      } else {
        let public = dict_bytes(&fields, "public_key").map_err(fail)?;
        let public: [u8; 32] = public
          .as_slice()
          .try_into()
          .map_err(|_| fail("an X25519 public key is 32 bytes".to_string()))?;
        x25519_der::pem_encode("PUBLIC KEY", &x25519_der::pub_to_der(&public))
      }
    },
    other => {
      return Err(format!(
        "key_to_pem(): `type` must be \"rsa\", \"ecdsa\", \"ed25519\" or \"x25519\", got \"{}\"",
        other
      ));
    },
  };

  Ok(string_value(ctx, pem))
}
