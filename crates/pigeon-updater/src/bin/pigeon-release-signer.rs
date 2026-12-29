#![forbid(unsafe_code)]

use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::{SubsecRound, Utc};
use clap::{Args, Parser, Subcommand};
use pigeon_updater::{
    MacOsVersion, ReleaseSigningKey, Sha256Digest, UNMARKED_MAX_SCHEMA_VERSION, UpdateArtifact,
    UpdateManifest, UpdatePublicKey, UpdateTarget, schema_signing_payload, signing_payload,
};
use semver::Version;
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::Zeroizing;

const SIGNING_KEY_ENV: &str = "PIGEON_UPDATER_SIGNING_KEY";

/// Signs Pigeon releases for the built-in updater.
#[derive(Parser)]
#[command(name = "pigeon-release-signer", version)]
struct Cli {
    #[command(subcommand)]
    command: ReleaseCommand,
}

#[derive(Subcommand)]
enum ReleaseCommand {
    /// Create an Ed25519 key pair. Prints the public key and saves the private key.
    Keygen {
        /// New file for the private key. An existing file is never replaced.
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the public key that belongs to a private key.
    PublicKey {
        #[command(flatten)]
        key: KeySource,
        /// Fail unless the private key belongs to this public key, the one inside the app.
        #[arg(long)]
        expect: Option<UpdatePublicKey>,
    },
    /// Sign an archive and write it into latest.json.
    Sign(Box<SignArgs>),
    /// Print `true` when a version is higher than the one in a published latest.json, else `false`.
    IsNewer {
        #[arg(long)]
        version: Version,
        #[arg(long)]
        published: PathBuf,
    },
}

#[derive(Args)]
struct KeySource {
    /// Private key file. Without it, the key is read from PIGEON_UPDATER_SIGNING_KEY.
    #[arg(long)]
    key: Option<PathBuf>,
}

#[derive(Args)]
struct SignArgs {
    /// The .zip file that contains Pigeon.app.
    #[arg(long)]
    archive: PathBuf,
    #[arg(long)]
    version: Version,
    /// macos-aarch64, macos-x86_64, macos-universal, windows-x86_64, windows-aarch64, linux-x86_64, or linux-aarch64.
    #[arg(long)]
    target: UpdateTarget,
    /// The https address where people will download the archive.
    #[arg(long, value_parser = parse_https_url)]
    url: Url,
    #[command(flatten)]
    notes: Notes,
    /// The oldest macOS version that can run this release, such as 14.0.
    #[arg(long)]
    min_macos_version: Option<MacOsVersion>,
    /// SCHEMA_VERSION of pigeon-store in this release, the newest mailbox it can open.
    #[arg(long)]
    max_schema_version: Option<i32>,
    #[command(flatten)]
    key: KeySource,
    /// Fail unless the private key belongs to this public key, the one inside the app.
    #[arg(long)]
    public_key: Option<UpdatePublicKey>,
    /// Manifest to create, or to merge into when it already describes this version.
    #[arg(long, default_value = "latest.json")]
    manifest: PathBuf,
}

#[derive(Args)]
#[group(multiple = false)]
struct Notes {
    #[arg(long)]
    notes: Option<String>,
    #[arg(long)]
    notes_file: Option<PathBuf>,
}

impl Notes {
    fn read(self) -> Result<Option<String>, Box<dyn Error>> {
        match self.notes_file {
            Some(file) => Ok(Some(read_text(&file)?.trim().to_string())),
            None => Ok(self.notes),
        }
    }
}

impl KeySource {
    fn read(&self) -> Result<ReleaseSigningKey, Box<dyn Error>> {
        let text = match &self.key {
            Some(file) => read_private_key(file)?,
            None => Zeroizing::new(
                std::env::var(SIGNING_KEY_ENV)
                    .map_err(|_| format!("pass --key or set {SIGNING_KEY_ENV}"))?,
            ),
        };
        Ok(text.parse()?)
    }
}

fn parse_https_url(text: &str) -> Result<Url, String> {
    let url = Url::parse(text).map_err(|err| err.to_string())?;
    if url.scheme() != "https" {
        return Err("Pigeon only downloads updates over https".to_string());
    }
    Ok(url)
}

fn read_text(file: &Path) -> Result<String, String> {
    fs::read_to_string(file).map_err(|err| format!("could not read {}: {err}", file.display()))
}

fn read_private_key(file: &Path) -> Result<Zeroizing<String>, String> {
    let text = Zeroizing::new(read_text(file)?);
    #[cfg(unix)]
    {
        let mode = fs::metadata(file).map_err(|err| err.to_string())?.mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "other users can read {}. Run: chmod 600 {}",
                file.display(),
                file.display()
            ));
        }
    }
    Ok(text)
}

fn keygen(out: &Path) -> Result<(), Box<dyn Error>> {
    let key = ReleaseSigningKey::generate()?;
    let public_key = key.public_key()?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(out)
        .map_err(|err| format!("could not create {}: {err}", out.display()))?;
    writeln!(file, "{}", key.seed_base64().as_str())?;
    file.sync_all()?;
    println!("private key  {}", out.display());
    println!("public key   {}", public_key.to_base64());
    println!("        hex  {}", public_key.to_hex());
    Ok(())
}

fn public_key_of(
    key: &ReleaseSigningKey,
    expected: Option<UpdatePublicKey>,
) -> Result<UpdatePublicKey, Box<dyn Error>> {
    let public_key = key.public_key()?;
    if expected.is_some_and(|expected| expected != public_key) {
        return Err("this private key does not belong to the public key in the app".into());
    }
    Ok(public_key)
}

fn print_public_key(
    key: &KeySource,
    expected: Option<UpdatePublicKey>,
) -> Result<(), Box<dyn Error>> {
    println!("{}", public_key_of(&key.read()?, expected)?.to_base64());
    Ok(())
}

fn hash_archive(archive: &Path) -> io::Result<(Sha256Digest, u64)> {
    let mut file = File::open(archive)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    let mut size_bytes = 0;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok((Sha256Digest::finish(hasher), size_bytes));
        }
        hasher.update(&buffer[..read]);
        size_bytes += read as u64;
    }
}

/// Returns the manifest to add an artifact to: the one on disk when it describes `version`, and an
/// empty one when it is missing or older.
fn manifest_for(file: &Path, version: &Version) -> Result<UpdateManifest, Box<dyn Error>> {
    let fresh = UpdateManifest {
        version: version.clone(),
        pub_date: Utc::now().trunc_subsecs(0),
        notes: String::new(),
        min_macos_version: None,
        max_schema_version: UNMARKED_MAX_SCHEMA_VERSION,
        artifacts: Default::default(),
    };
    let existing = match fs::read(file) {
        Ok(json) => UpdateManifest::parse(&json)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(fresh),
        Err(err) => return Err(format!("could not read {}: {err}", file.display()).into()),
    };
    if existing.version > *version {
        let newer = existing.version;
        return Err(format!("{} already offers {newer}", file.display()).into());
    }
    Ok(if existing.version == *version {
        existing
    } else {
        fresh
    })
}

fn sign(args: SignArgs) -> Result<(), Box<dyn Error>> {
    let key = args.key.read()?;
    let public_key = public_key_of(&key, args.public_key)?;

    let (sha256, size_bytes) = hash_archive(&args.archive)
        .map_err(|err| format!("could not read {}: {err}", args.archive.display()))?;
    let payload = signing_payload(&args.version, args.target, sha256, size_bytes);
    let ed25519_signature = key.sign(&payload);
    public_key.verify(&payload, &ed25519_signature)?;

    let mut manifest = manifest_for(&args.manifest, &args.version)?;
    if let Some(notes) = args.notes.read()? {
        manifest.notes = notes;
    }
    if args.min_macos_version.is_some() {
        manifest.min_macos_version = args.min_macos_version;
    }
    if let Some(max_schema_version) = args.max_schema_version {
        manifest.max_schema_version = max_schema_version;
    }
    let (artifact_max_schema_version, max_schema_signature) =
        if let Some(max_schema_version) = args.max_schema_version {
            let schema_payload = schema_signing_payload(
                &args.version,
                args.target,
                sha256,
                size_bytes,
                max_schema_version,
            );
            let signature = key.sign(&schema_payload);
            public_key.verify(&schema_payload, &signature)?;
            (Some(max_schema_version), Some(signature))
        } else {
            (None, None)
        };
    manifest.artifacts.insert(
        args.target.to_string(),
        UpdateArtifact {
            url: args.url.to_string(),
            sha256: sha256.to_string(),
            size_bytes,
            ed25519_signature,
            max_schema_version: artifact_max_schema_version,
            max_schema_signature,
        },
    );

    let draft = args.manifest.with_extension("json.tmp");
    fs::write(&draft, serde_json::to_vec_pretty(&manifest)?)?;
    fs::rename(&draft, &args.manifest)?;
    println!(
        "signed {} {} ({size_bytes} bytes) in {}",
        args.version,
        args.target,
        args.manifest.display()
    );
    Ok(())
}

fn print_is_newer(version: &Version, published: &Path) -> Result<(), Box<dyn Error>> {
    let published = UpdateManifest::parse(read_text(published)?.as_bytes())?;
    println!("{}", version.cmp_precedence(&published.version).is_gt());
    Ok(())
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        ReleaseCommand::Keygen { out } => keygen(&out),
        ReleaseCommand::PublicKey { key, expect } => print_public_key(&key, expect),
        ReleaseCommand::Sign(args) => sign(*args),
        ReleaseCommand::IsNewer { version, published } => print_is_newer(&version, &published),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
