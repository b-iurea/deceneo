//! Keys: the operator's, which sign commands, and the clients', which open the
//! API.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::anyhow;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_proto::{Command, SignedCommand, sign};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::{self, Shared};

/// The file `keygen` writes: the name travels with the key, so that nobody has
/// to remember which is which.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    key_id: String,
    /// Base64 of the 32 bytes of an Ed25519 private key.
    private_key: String,
}

/// The key of an operator.
pub struct Signer {
    id: String,
    key: SigningKey,
}

impl Signer {
    /// Reads the file `keygen` wrote.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = files::read(path, Shared::Nobody)?;
        // The reasons of `toml` can show the line, which is the key.
        let unusable = || anyhow!("{} is not a key made by keygen", path.display());
        let file: KeyFile = toml::from_str(&text).map_err(|_| unusable())?;
        let bytes = STANDARD.decode(file.private_key).map_err(|_| unusable())?;
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| unusable())?;
        Ok(Self {
            id: file.key_id,
            key: SigningKey::from_bytes(&bytes),
        })
    }

    pub fn sign(&self, command: &Command) -> SignedCommand {
        sign(command, &self.id, &self.key)
    }
}

/// Makes a key named `id`, writes it to `path` and gives back its public half
/// as the agents want it.
pub fn keygen(id: &str, path: &Path) -> anyhow::Result<String> {
    let bytes = random()?;
    let key = SigningKey::from_bytes(&bytes);
    let file = KeyFile {
        key_id: id.to_owned(),
        private_key: STANDARD.encode(bytes),
    };
    files::create(path, &toml::to_string(&file)?)?;
    Ok(STANDARD.encode(key.verifying_key().as_bytes()))
}

/// A new key for a client, and its hash as `key_sha256` wants it. The beginning
/// makes it easy to find one that has ended up where it should not be.
pub fn client_key() -> anyhow::Result<(String, String)> {
    let key = format!("deceneo-{}", hex(&random()?));
    let hash = hex(&Sha256::digest(&key));
    Ok((key, hash))
}

/// A name for a command that no other has.
pub fn command_id() -> anyhow::Result<String> {
    let bytes = random()?;
    let (half, _) = bytes.split_at(16);
    Ok(hex(half))
}

/// 256 bits from the system.
fn random() -> anyhow::Result<[u8; 32]> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow!("the system gives no random numbers: {error}"))?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing to a string does not fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}
