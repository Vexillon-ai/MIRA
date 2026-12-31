// SPDX-License-Identifier: AGPL-3.0-or-later

// src/living_avatar/pack.rs
//! Runtime staging of the Living Avatar asset pack into a writable data dir.
//!
//! MIRA's **own** avatar head is committed under
//! `assets/living-avatar/mira-character/` (CC-BY-4.0 — see its `LICENSE`) and
//! **embedded into the binary** via `include_dir!`, so MIRA's head ships with
//! MIRA and is always present.
//!
//! The Living Avatar **package** — the engine (sandboxed host page + renderer
//! SDK) and the demo characters — is a separate, **proprietary** product (free
//! for personal / non-commercial use; a paid license is required for commercial
//! or organisational use). MIRA does **not** bundle or redistribute it: the
//! instance *pulls* it on demand from the public release at
//! `github.com/Vexillon-ai/living-avatar`, under that package's own license, when
//! an admin runs `mira vendor-avatar` or clicks Fetch avatar assets. Everything
//! is served from a writable data dir (`<data_dir>/living-avatar/<version>/`).
//!
//! ## Trust model (why there is no signature check here)
//!
//! The committed lockfiles (`web/living-avatar*.lock.json`) are **embedded into
//! the binary** via `include_str!` — they carry no avatar bytes, only a pinned
//! SHA-256 + byte size for every file (plus the pinned signing key, used by the
//! `scripts/vendor-living-avatar.mjs` *update* path). Because the pinned hashes
//! live in the trusted binary and SHA-256 is preimage-resistant, verifying every
//! embedded/downloaded byte against the pinned hash fully protects integrity: a
//! tampered GitHub asset — or a corrupted embedded copy — cannot match the
//! pinned hash. The ed25519 manifest signature is therefore verified where it
//! matters — in the vendor script, when the lockfile itself is produced/updated —
//! not again at runtime against hashes we already trust. (This mirrors how
//! package managers enforce a committed lockfile's hashes without re-checking
//! upstream signatures on every install.)
//!
//! The **MIRA head** is staged from the embedded copy by default (a local release
//! dir overrides it, dev / refresh); the proprietary engine + demo characters are
//! pulled from the signed public release.

use std::io::Read;
use std::path::PathBuf;

use include_dir::{Dir, include_dir};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::MiraConfig;

/// Committed integrity pins, embedded so the binary can verify with no source
/// tree. Public data (hashes + pinned key); no avatar bytes.
const SAMPLES_LOCK: &str = include_str!("../../web/living-avatar-samples.lock.json");
const MIRA_LOCK: &str = include_str!("../../web/living-avatar.lock.json");

/// MIRA's own avatar head (CC-BY-4.0), embedded so it ships with every binary.
/// The paths inside match the MIRA lockfile's `files[].file` (e.g.
/// `character/mira-head-r43a-morphs.glb`).
static MIRA_CHARACTER: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/assets/living-avatar/mira-character");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lock {
    version: String,
    #[serde(default)]
    public_repo: Option<String>,
    #[serde(default)]
    download_asset: Option<String>,
    #[serde(default)]
    strip_prefix: String,
    files: Vec<LockFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockFile {
    file: String,
    #[serde(default)]
    dest: Option<String>,
    sha256: String,
    bytes: u64,
}

/// The vendored path for a lock entry: an explicit `dest`, else the file path
/// with `stripPrefix` removed (maps the signed layout to the served layout).
fn dest_of(lock: &Lock, e: &LockFile) -> String {
    if let Some(d) = &e.dest {
        return d.clone();
    }
    if !lock.strip_prefix.is_empty() && e.file.starts_with(&lock.strip_prefix) {
        return e.file[lock.strip_prefix.len()..].to_string();
    }
    e.file.clone()
}

struct Staged {
    dest: String,
    bytes: Vec<u8>,
}

fn sha256_hex(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    hex::encode(h.finalize())
}

/// A pinned-file source: the embedded MIRA head, a local release directory (a
/// dev override for the MIRA head), or an in-memory release zip (the pulled
/// Living Avatar package, with the `living-avatar-<version>/` top-level prefix the
/// release tooling adds).
enum Source {
    /// Files embedded in the binary (MIRA's own head, `include_dir!`).
    Embedded(&'static Dir<'static>),
    Dir(PathBuf),
    Zip {
        archive: zip::ZipArchive<std::io::Cursor<Vec<u8>>>,
        prefix: String,
    },
}

impl Source {
    fn read(&mut self, file: &str) -> Result<Vec<u8>, String> {
        match self {
            Source::Embedded(dir) => dir
                .get_file(file)
                .map(|f| f.contents().to_vec())
                .ok_or_else(|| format!("embedded MIRA pack is missing {file}")),
            Source::Dir(root) => {
                std::fs::read(root.join(file)).map_err(|e| format!("read {file}: {e}"))
            }
            Source::Zip { archive, prefix } => {
                let name = format!("{prefix}{file}");
                let mut f = archive
                    .by_name(&name)
                    .map_err(|_| format!("release zip is missing {name}"))?;
                let mut buf = Vec::with_capacity(f.size() as usize);
                f.read_to_end(&mut buf)
                    .map_err(|e| format!("zip read {name}: {e}"))?;
                Ok(buf)
            }
        }
    }
}

/// Read every pinned file from `src` and verify its size + SHA-256 against the
/// lockfile before accepting a single byte. Returns the staged (dest, bytes).
fn verify_and_stage(src: &mut Source, lock: &Lock) -> Result<Vec<Staged>, String> {
    let mut staged = Vec::with_capacity(lock.files.len());
    for e in &lock.files {
        let bytes = src.read(&e.file)?;
        if bytes.len() as u64 != e.bytes {
            return Err(format!(
                "{}: size {} does not match the pinned {}",
                e.file,
                bytes.len(),
                e.bytes
            ));
        }
        let got = sha256_hex(&bytes);
        if got != e.sha256 {
            return Err(format!(
                "{}: SHA-256 does not match the lockfile (got {}…) — refusing",
                e.file,
                &got[..12.min(got.len())]
            ));
        }
        staged.push(Staged {
            dest: dest_of(lock, e),
            bytes,
        });
    }
    Ok(staged)
}

/// Download the public release zip from the GitHub release named by the lockfile.
fn download_public_zip(lock: &Lock) -> Result<Vec<u8>, String> {
    let repo = lock.public_repo.as_deref().unwrap_or("Vexillon-ai/living-avatar");
    let asset = lock
        .download_asset
        .clone()
        .unwrap_or_else(|| format!("living-avatar-{}.zip", lock.version));
    let url = format!(
        "https://github.com/{repo}/releases/download/v{}/{asset}",
        lock.version
    );
    let client = reqwest::blocking::Client::builder()
        .user_agent("mira-living-avatar")
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| format!("download {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download {url}: HTTP {}", resp.status()));
    }
    Ok(resp.bytes().map_err(|e| format!("download body: {e}"))?.to_vec())
}

/// Open the downloaded zip and find the top-level prefix (e.g.
/// `living-avatar-<version>/`) that contains the pinned files.
fn open_public_zip(zip_bytes: Vec<u8>, lock: &Lock) -> Result<Source, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| format!("open release zip: {e}"))?;
    let anchor = &lock.files.first().ok_or("samples lockfile has no files")?.file;
    let suffix = format!("/{anchor}");
    let mut prefix = None;
    for i in 0..archive.len() {
        let name = {
            let f = archive.by_index(i).map_err(|e| e.to_string())?;
            f.name().map_err(|e| e.to_string())?.to_string()
        };
        if name == *anchor {
            prefix = Some(String::new());
            break;
        }
        if name.ends_with(&suffix) {
            prefix = Some(name[..name.len() - anchor.len()].to_string());
            break;
        }
    }
    let prefix = prefix.ok_or("release zip does not contain the pinned files")?;
    Ok(Source::Zip { archive, prefix })
}

// ── Catalog (the merged character list the web UI reads) ──────────────────────

#[derive(serde::Serialize)]
struct CatalogChar {
    id: String,
    name: String,
    manifest: String,
    glb: String,
    #[serde(rename = "svgManifest", skip_serializing_if = "Option::is_none")]
    svg_manifest: Option<String>,
}

#[derive(serde::Serialize)]
struct Catalog {
    version: String,
    default: String,
    characters: Vec<CatalogChar>,
}

#[derive(Deserialize)]
struct IndexEntry {
    id: String,
    name: String,
    manifest: String,
    glb: String,
}

fn find_dest<'a>(staged: &'a [Staged], suffix: &str) -> Option<&'a str> {
    staged.iter().find(|s| s.dest.ends_with(suffix)).map(|s| s.dest.as_str())
}

fn build_catalog(
    version: &str,
    mira: &[Staged],
    samples: &[Staged],
) -> Result<(String, usize), String> {
    let mut characters: Vec<CatalogChar> = Vec::new();

    if !mira.is_empty() {
        let manifest = find_dest(mira, "character/manifest.json")
            .ok_or("MIRA pack: character/manifest.json not staged")?;
        let glb = mira
            .iter()
            .find(|s| s.dest.ends_with(".glb") && s.dest.starts_with("character/"))
            .map(|s| s.dest.as_str())
            .ok_or("MIRA pack: head .glb not staged")?;
        let svg = find_dest(mira, "character/svg-manifest.json");
        characters.push(CatalogChar {
            id: "mira".into(),
            name: "MIRA".into(),
            manifest: manifest.into(),
            glb: glb.into(),
            svg_manifest: svg.map(str::to_string),
        });
    }

    if let Some(idx) = samples.iter().find(|s| s.dest == "characters/index.json") {
        let entries: Vec<IndexEntry> = serde_json::from_slice(&idx.bytes)
            .map_err(|e| format!("samples characters/index.json: {e}"))?;
        for c in entries {
            if !samples.iter().any(|s| s.dest == c.glb) {
                return Err(format!(
                    "catalog: sample '{}' glb {} is not a verified staged file",
                    c.id, c.glb
                ));
            }
            characters.push(CatalogChar {
                id: c.id,
                name: c.name,
                manifest: c.manifest,
                glb: c.glb,
                svg_manifest: None,
            });
        }
    }

    let default = if characters.iter().any(|c| c.id == "mira") {
        "mira".to_string()
    } else {
        characters.first().map(|c| c.id.clone()).unwrap_or_else(|| "mira".to_string())
    };
    let count = characters.len();
    let catalog = Catalog {
        version: version.to_string(),
        default,
        characters,
    };
    let json = serde_json::to_string_pretty(&catalog)
        .map_err(|e| format!("serialize catalog: {e}"))?
        + "\n";
    Ok((json, count))
}

// ── Public API ────────────────────────────────────────────────────────────────

/// The served root (`<data_dir>/living-avatar`), mounted at `/living-avatar`.
/// The versioned pack lives under `<root>/<version>/`.
pub fn pack_base(config: &MiraConfig) -> PathBuf {
    config.data_dir_path().join("living-avatar")
}

/// The pinned Living Avatar package version, read from the embedded samples
/// lockfile — the single source of truth for the served path
/// `/living-avatar/<version>/…` and the install dir `<data_dir>/living-avatar/
/// <version>/`. Returns `None` only if the compiled-in lock JSON is somehow
/// unparseable (unit tests guard that it parses), so a correctly built binary
/// always gets a value.
pub fn current_version() -> Option<String> {
    serde_json::from_str::<Lock>(SAMPLES_LOCK)
        .ok()
        .map(|l| l.version)
}

/// Options for [`vendor`].
#[derive(Default)]
pub struct VendorOptions {
    /// Optional local release dir to source the MIRA head from instead of the
    /// embedded copy (dev / refresh). When `None`, the embedded CC-BY head is
    /// used, so MIRA is always present.
    pub mira_release_dir: Option<PathBuf>,
}

/// What a successful [`vendor`] produced.
pub struct VendorReport {
    /// Always `true` now — the MIRA head is embedded and always staged.
    pub mira_present: bool,
    pub sample_files: usize,
    pub characters: usize,
    pub dest: PathBuf,
}

/// Stage the embedded MIRA head, download + verify the public pack, then install
/// it atomically under `<data_dir>/living-avatar/<version>/`.
/// Blocking (network + disk) — call off the async runtime or via `spawn_blocking`.
pub fn vendor(config: &MiraConfig, opts: &VendorOptions) -> Result<VendorReport, String> {
    let samples: Lock =
        serde_json::from_str(SAMPLES_LOCK).map_err(|e| format!("samples lockfile: {e}"))?;
    let version = samples.version.clone();

    // MIRA's own head — embedded in the binary by default (CC-BY-4.0), or read
    // from a local release dir when one is supplied (dev / refresh). Always
    // staged, so every install has MIRA.
    let mira: Lock =
        serde_json::from_str(MIRA_LOCK).map_err(|e| format!("MIRA lockfile: {e}"))?;
    let mut mira_src = match &opts.mira_release_dir {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(format!("MIRA release dir not found: {}", dir.display()));
            }
            Source::Dir(dir.clone())
        }
        None => Source::Embedded(&MIRA_CHARACTER),
    };
    let mira_staged = verify_and_stage(&mut mira_src, &mira)?;

    // Public pack — verified download.
    let zip = download_public_zip(&samples)?;
    let mut src = open_public_zip(zip, &samples)?;
    let sample_staged = verify_and_stage(&mut src, &samples)?;

    let (catalog_json, characters) = build_catalog(&version, &mira_staged, &sample_staged)?;

    // Install atomically: write into a temp sibling, then swap it into place.
    let base = pack_base(config);
    std::fs::create_dir_all(&base).map_err(|e| format!("mkdir {}: {e}", base.display()))?;
    let dest_root = base.join(&version);
    let tmp = base.join(format!(".{version}.tmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);

    let write_all = || -> Result<(), String> {
        for s in mira_staged.iter().chain(sample_staged.iter()) {
            let out = tmp.join(&s.dest);
            if let Some(p) = out.parent() {
                std::fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
            }
            std::fs::write(&out, &s.bytes).map_err(|e| format!("write {}: {e}", out.display()))?;
        }
        std::fs::write(tmp.join("catalog.json"), catalog_json.as_bytes())
            .map_err(|e| format!("write catalog.json: {e}"))?;
        Ok(())
    };
    if let Err(e) = write_all() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }

    let _ = std::fs::remove_dir_all(&dest_root);
    std::fs::rename(&tmp, &dest_root).map_err(|e| {
        let _ = std::fs::remove_dir_all(&tmp);
        format!("install into {}: {e}", dest_root.display())
    })?;

    Ok(VendorReport {
        mira_present: !mira_staged.is_empty(),
        sample_files: sample_staged.len(),
        characters,
        dest: dest_root,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfiles_parse_and_pin_files() {
        let s: Lock = serde_json::from_str(SAMPLES_LOCK).expect("samples lock parses");
        assert!(!s.files.is_empty());
        assert_eq!(s.strip_prefix, "assets/");
        assert_eq!(s.public_repo.as_deref(), Some("Vexillon-ai/living-avatar"));
        // every pinned file carries a 64-hex sha256 and a size
        for f in &s.files {
            assert_eq!(f.sha256.len(), 64, "{} sha256 len", f.file);
            assert!(f.bytes > 0, "{} bytes", f.file);
        }
        let m: Lock = serde_json::from_str(MIRA_LOCK).expect("mira lock parses");
        assert!(m.files.iter().any(|f| f.file.ends_with(".glb")));
    }

    #[test]
    fn dest_applies_strip_prefix_and_explicit_dest() {
        let lock: Lock = serde_json::from_str(SAMPLES_LOCK).unwrap();
        // host carries an explicit dest; characters are strip-prefixed.
        let host_name = format!("living-avatar-host-{}.html", lock.version);
        let host = lock
            .files
            .iter()
            .find(|f| f.file.ends_with(&host_name))
            .unwrap();
        assert_eq!(dest_of(&lock, host), "host-3d.html");
        let idx = lock
            .files
            .iter()
            .find(|f| f.file.ends_with("characters/index.json"))
            .unwrap();
        assert_eq!(dest_of(&lock, idx), "characters/index.json");
    }

    #[test]
    fn catalog_defaults_to_mira_when_present_else_first_sample() {
        let mira = vec![
            Staged { dest: "character/manifest.json".into(), bytes: b"{}".to_vec() },
            Staged { dest: "character/mira-head.glb".into(), bytes: b"glb".to_vec() },
        ];
        let idx = br#"[{"id":"tobi","name":"Tobi","manifest":"characters/tobi/m.json","glb":"characters/tobi/t.glb"}]"#;
        let samples = vec![
            Staged { dest: "characters/index.json".into(), bytes: idx.to_vec() },
            Staged { dest: "characters/tobi/t.glb".into(), bytes: b"glb".to_vec() },
        ];
        let (json, n) = build_catalog("1.1.0", &mira, &samples).unwrap();
        assert_eq!(n, 2);
        assert!(json.contains("\"default\": \"mira\""));
        // MIRA-absent → default falls back to the first sample
        let (json2, n2) = build_catalog("1.1.0", &[], &samples).unwrap();
        assert_eq!(n2, 1);
        assert!(json2.contains("\"default\": \"tobi\""));
    }
}
