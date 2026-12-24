use std::fmt;
use std::str::FromStr;

use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use zeroize::Zeroizing;

use crate::error::UpdateError;

const KEY_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;

/// Reads `N` bytes written as hex or as standard base64. The lengths never overlap.
fn decode_fixed<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.trim();
    let bytes = if text.len() == N * 2 {
        hex::decode(text).ok()?
    } else {
        BASE64.decode(text).ok()?
    };
    bytes.try_into().ok()
}

/// The Ed25519 key that every update must be signed with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct UpdatePublicKey([u8; KEY_LEN]);

impl UpdatePublicKey {
    pub fn to_base64(self) -> String {
        BASE64.encode(self.0)
    }

    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    pub fn verify(&self, payload: &str, signature: &str) -> Result<(), UpdateError> {
        let signature =
            decode_fixed::<SIGNATURE_LEN>(signature).ok_or(UpdateError::SignatureMismatch)?;
        UnparsedPublicKey::new(&ED25519, self.0)
            .verify(payload.as_bytes(), &signature)
            .map_err(|_| UpdateError::SignatureMismatch)
    }
}

impl fmt::Debug for UpdatePublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UpdatePublicKey({})", self.to_base64())
    }
}

impl FromStr for UpdatePublicKey {
    type Err = UpdateError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        decode_fixed(text).map(Self).ok_or_else(|| {
            UpdateError::InvalidKey("expected a 32-byte Ed25519 public key in hex or base64".into())
        })
    }
}

/// The private half, used only by the release tool.
pub struct ReleaseSigningKey {
    pair: Ed25519KeyPair,
    seed: Zeroizing<[u8; KEY_LEN]>,
}

impl ReleaseSigningKey {
    pub fn generate() -> Result<Self, UpdateError> {
        let mut seed = Zeroizing::new([0_u8; KEY_LEN]);
        aws_lc_rs::rand::fill(seed.as_mut_slice())
            .map_err(|_| UpdateError::InvalidKey("could not read random bytes".into()))?;
        Self::from_seed(seed)
    }

    fn from_seed(seed: Zeroizing<[u8; KEY_LEN]>) -> Result<Self, UpdateError> {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed.as_slice())
            .map_err(|err| UpdateError::InvalidKey(err.to_string()))?;
        Ok(Self { pair, seed })
    }

    pub fn seed_base64(&self) -> Zeroizing<String> {
        Zeroizing::new(BASE64.encode(self.seed.as_slice()))
    }

    pub fn public_key(&self) -> Result<UpdatePublicKey, UpdateError> {
        <[u8; KEY_LEN]>::try_from(self.pair.public_key().as_ref())
            .map(UpdatePublicKey)
            .map_err(|_| UpdateError::InvalidKey("unexpected public key length".into()))
    }

    pub fn sign(&self, payload: &str) -> String {
        BASE64.encode(self.pair.sign(payload.as_bytes()))
    }
}

impl fmt::Debug for ReleaseSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReleaseSigningKey").finish_non_exhaustive()
    }
}

impl FromStr for ReleaseSigningKey {
    type Err = UpdateError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let seed = decode_fixed(text).ok_or_else(|| {
            UpdateError::InvalidKey("expected a 32-byte Ed25519 seed in hex or base64".into())
        })?;
        Self::from_seed(Zeroizing::new(seed))
    }
}
