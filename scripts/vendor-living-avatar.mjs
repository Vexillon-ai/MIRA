// vendor-living-avatar.mjs — copy the pinned, signed Living Avatar release(s)
// into MIRA's web static tree, verifying each one's ed25519 signature AND every
// file's SHA-256 against its lockfile before writing a single byte, then emit a
// merged `catalog.json` the web UI reads to offer an avatar picker.
//
//   node scripts/vendor-living-avatar.mjs [<release-dir>] [--require]
//
// Two sources are vendored into the same git-ignored destDir:
//
//   1. The MIRA character pack — MIRA's OWN head, CC-BY-4.0
//      (`web/living-avatar.lock.json`): the branded `character/` (MIRA's head +
//      its SVG facial layer). In MIRA itself this ships embedded; this script's
//      MIRA path is for dev/refresh from a local release dir. The host page and
//      SDK come from the public package (below).
//      Release dir resolution (first that exists, unless given as argv):
//        argv[2]  →  $LIVING_AVATAR_RELEASE_DIR  →  the local dev path.
//
//   2. The Living Avatar PACKAGE — the PROPRIETARY public release
//      (`web/living-avatar-samples.lock.json`): the engine (host page
//      host-3d.html + SDK host-sdk.mjs) and the demo characters (Tobi, Lumi,
//      Koda, …) under `assets/characters/`, re-rooted to `characters/`. Free for
//      personal/non-commercial use; paid for commercial/org. Resolution:
//        $LIVING_AVATAR_PUBLIC_RELEASE_DIR  →  <release-dir>/../public/<version>
//        →  DOWNLOAD the signed release zip from GitHub (decision (a)).
//      `--download` forces the download path even when a local dir exists. The
//      download is only transport: the pinned signing key AND every file hash in
//      the committed lockfile are the trust anchors, so a tampered asset fails
//      the SAME verify path. Absent/unreachable → skipped (picker degrades to
//      MIRA only, or the feature stays unavailable if MIRA is also absent).
//
// The Living Avatar package (engine + demo characters) is PROPRIETARY (free
// personal/non-commercial; paid for commercial/org) and is pulled, not bundled —
// its vendored bytes are git-ignored (see .gitignore) and NEVER committed. (The
// MIRA head itself is CC-BY-4.0 and in MIRA ships embedded; here it comes from a
// local dir for dev/refresh.) This
// script reproduces them from the pinned, signed releases.
//
// Exit codes: 0 = vendored OK (or the MIRA release is absent and --require not
//                 set — samples absence is always soft);
//             1 = verification failed (tampered / wrong key / hash mismatch);
//             2 = usage / lockfile error / MIRA release absent with --require.
//
// Node built-ins only (no deps, no network). Signed payload convention (shared
// by both releases' signing.mjs): JSON.stringify(parsed manifest) compact, the
// signature base64 in the sig file.

import { createHash, createPublicKey, verify as edVerify } from "node:crypto";
import {
  readFileSync, writeFileSync, existsSync, mkdirSync, mkdtempSync, rmSync, statSync, readdirSync,
} from "node:fs";
import { join, dirname, resolve as pathResolve } from "node:path";
import { fileURLToPath } from "node:url";
import { inflateRawSync } from "node:zlib";
import { tmpdir } from "node:os";

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO = pathResolve(HERE, "..");
const LOCK_PATH = join(REPO, "web", "living-avatar.lock.json");
const SAMPLES_LOCK_PATH = join(REPO, "web", "living-avatar-samples.lock.json");
const DEFAULT_DEV_RELEASE =
  "/home/user/living-avatar/release/1.1.0";

const args = process.argv.slice(2);
const require_ = args.includes("--require");
const forceDownload = args.includes("--download");
const posArgs = args.filter((a) => !a.startsWith("--"));

function die(code, msg) {
  console.error(`vendor-living-avatar: ${msg}`);
  process.exit(code);
}

const sha256hex = (buf) => createHash("sha256").update(buf).digest("hex");

// ── Verify a signed release against a lockfile and stage its pinned files ──────
// Returns [{ dest, buf }] where `dest` is the path under destRoot to write. Does
// not touch disk. `stripPrefix` maps the signed manifest path to the vendored
// path (e.g. "assets/" → vendored at "characters/…"). Throws via die() on any
// signature / key / hash mismatch.
function verifyAndStage(releaseDir, lock, { manifestName, sigName, pubName, stripPrefix = "" }) {
  for (const f of [manifestName, sigName, pubName]) {
    if (!existsSync(join(releaseDir, f))) die(1, `${lock.name}: release is missing ${f}`);
  }
  const manifestObj = JSON.parse(readFileSync(join(releaseDir, manifestName), "utf8"));
  const sigB64 = readFileSync(join(releaseDir, sigName), "utf8").trim();
  const pubPem = readFileSync(join(releaseDir, pubName), "utf8");

  let pubKey;
  try {
    pubKey = createPublicKey(pubPem);
  } catch (e) {
    die(1, `${lock.name}: signing public key is not valid: ${e.message}`);
  }
  const releaseKeyB64 = pubKey.export({ type: "spki", format: "der" }).toString("base64");
  if (releaseKeyB64 !== lock.signingKeySpkiB64) {
    die(
      1,
      `${lock.name}: release is signed with a key that is NOT the pinned key — refusing.\n` +
        `  pinned:  ${lock.signingKeySpkiB64}\n  release: ${releaseKeyB64}`,
    );
  }
  const manifestBytes = Buffer.from(JSON.stringify(manifestObj), "utf8");
  if (!edVerify(null, manifestBytes, pubKey, Buffer.from(sigB64, "base64"))) {
    die(1, `${lock.name}: release manifest SIGNATURE IS INVALID — refusing.`);
  }

  const manifestByFile = new Map(manifestObj.files.map((e) => [e.file, e]));
  const staged = [];
  for (const entry of lock.files) {
    const src = join(releaseDir, entry.file);
    if (!existsSync(src)) die(1, `${lock.name}: release is missing ${entry.file}`);
    const buf = readFileSync(src);
    const got = sha256hex(buf);
    if (got !== entry.sha256) {
      die(1, `${entry.file}: sha256 does not match the lockfile (got ${got.slice(0, 12)}…)`);
    }
    if (buf.length !== entry.bytes) {
      die(1, `${entry.file}: size ${buf.length} != pinned ${entry.bytes}`);
    }
    const mf = manifestByFile.get(entry.file);
    if (!mf || mf.sha256 !== entry.sha256) {
      die(1, `${entry.file}: lockfile hash disagrees with the release manifest`);
    }
    const dest = entry.dest
      ? entry.dest
      : stripPrefix && entry.file.startsWith(stripPrefix)
        ? entry.file.slice(stripPrefix.length)
        : entry.file;
    staged.push({ dest, buf, sha256: entry.sha256, bytes: entry.bytes });
  }
  return staged;
}

// ── Decision (a): download the PUBLIC release from GitHub when it is not local ──
// The samples + host + SDK ship in a signed release on the public GitHub repo.
// When no local public release dir is present (a fresh checkout / CI / a non-dev
// install), fetch the release zip and extract it to a temp dir, then feed the
// SAME verifyAndStage path. SECURITY: the pinned signing key AND every file hash
// live in the committed lockfile, so the network is only transport — a tampered
// download fails verification exactly as a tampered local dir would. The
// MIRA head is not part of the public package and is never downloaded here; it
// comes only from the local pinned release when present (in MIRA it ships embedded).

async function httpGetBuffer(url) {
  const res = await fetch(url, {
    redirect: "follow",
    headers: { "User-Agent": "mira-vendor-living-avatar" },
  });
  if (!res.ok) throw new Error(`GET ${url} → HTTP ${res.status}`);
  return Buffer.from(await res.arrayBuffer());
}

// Minimal ZIP extractor (stored + deflate), driven by the central directory so it
// is immune to streaming data descriptors. Node has no built-in unzip; this keeps
// the script dependency-free. Sufficient for the release's own zip tooling.
function unzipToDir(zipBuf, destRoot) {
  const EOCD = 0x06054b50, CEN = 0x02014b50, LFH = 0x04034b50;
  let p = zipBuf.length - 22;
  while (p >= 0 && zipBuf.readUInt32LE(p) !== EOCD) p--;
  if (p < 0) throw new Error("zip: no end-of-central-directory record");
  const count = zipBuf.readUInt16LE(p + 10);
  let off = zipBuf.readUInt32LE(p + 16);
  for (let i = 0; i < count; i++) {
    if (zipBuf.readUInt32LE(off) !== CEN) throw new Error("zip: bad central-directory entry");
    const method = zipBuf.readUInt16LE(off + 10);
    const compSize = zipBuf.readUInt32LE(off + 20);
    const nameLen = zipBuf.readUInt16LE(off + 28);
    const extraLen = zipBuf.readUInt16LE(off + 30);
    const commentLen = zipBuf.readUInt16LE(off + 32);
    const lho = zipBuf.readUInt32LE(off + 42);
    const name = zipBuf.toString("utf8", off + 46, off + 46 + nameLen);
    off += 46 + nameLen + extraLen + commentLen;
    if (name.endsWith("/")) continue;                        // directory entry
    if (name.includes("..")) throw new Error(`zip: unsafe path "${name}"`);
    if (zipBuf.readUInt32LE(lho) !== LFH) throw new Error(`zip: bad local header for "${name}"`);
    const lNameLen = zipBuf.readUInt16LE(lho + 26);
    const lExtraLen = zipBuf.readUInt16LE(lho + 28);
    const dataStart = lho + 30 + lNameLen + lExtraLen;
    const comp = zipBuf.subarray(dataStart, dataStart + compSize);
    let data;
    if (method === 0) data = Buffer.from(comp);
    else if (method === 8) data = inflateRawSync(comp);
    else throw new Error(`zip: unsupported compression ${method} for "${name}"`);
    const out = join(destRoot, name);
    if (out !== destRoot && !out.startsWith(destRoot + "/") && !out.startsWith(destRoot + "\\")) {
      throw new Error(`zip: path escapes dest: "${name}"`);
    }
    mkdirSync(dirname(out), { recursive: true });
    writeFileSync(out, data);
  }
}

// Find the folder that holds `manifestName` inside an extracted release (the zip
// may wrap everything in a top-level folder like `living-avatar-1.1.0/`).
function findReleaseRoot(root, manifestName) {
  if (existsSync(join(root, manifestName))) return root;
  for (const e of readdirSync(root, { withFileTypes: true })) {
    if (e.isDirectory() && existsSync(join(root, e.name, manifestName))) return join(root, e.name);
  }
  throw new Error(`downloaded release: ${manifestName} not found after extraction`);
}

// Resolve the public release dir: an explicit env dir, else the local dev path,
// else download+extract the signed GitHub release to a temp dir. Returns
// { dir, cleanup? }.
async function resolveOrDownloadPublic(samplesLock, version, localGuessDir, forceDownload) {
  const envDir = process.env.LIVING_AVATAR_PUBLIC_RELEASE_DIR;
  if (!forceDownload && envDir && existsSync(envDir)) return { dir: envDir };
  if (!forceDownload && existsSync(localGuessDir)) return { dir: localGuessDir };
  const repo = samplesLock.publicRepo || "Vexillon-ai/living-avatar";
  const asset = samplesLock.downloadAsset || `living-avatar-${version}.zip`;
  // Defense-in-depth: the lockfile is a committed trust anchor, but still
  // constrain the file-derived components that flow into the fetch URL to safe
  // shapes (the host is the constant github.com). owner/repo = exactly one
  // slash and no path traversal; version = strict semver; asset = a plain .zip.
  if (!/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(repo) || repo.includes("..")) {
    die(2, `refusing unsafe publicRepo in lockfile: "${repo}"`);
  }
  if (!/^\d+\.\d+\.\d+$/.test(version)) {
    die(2, `refusing unsafe version in lockfile: "${version}"`);
  }
  if (!/^[A-Za-z0-9._-]+\.zip$/.test(asset) || asset.includes("..")) {
    die(2, `refusing unsafe downloadAsset in lockfile: "${asset}"`);
  }
  const url = `https://github.com/${repo}/releases/download/v${version}/${asset}`;
  console.log(`vendor-living-avatar: public release not local — downloading ${url}`);
  const zip = await httpGetBuffer(url);
  // Unique, 0700, random-suffixed temp dir (no predictable name / TOCTOU).
  const tmp = mkdtempSync(join(tmpdir(), "mira-living-avatar-"));
  unzipToDir(zip, tmp);
  return { dir: findReleaseRoot(tmp, samplesLock.manifestName), cleanup: tmp };
}

// ── Load the committed MIRA integrity pin ─────────────────────────────────────
if (!existsSync(LOCK_PATH)) die(2, `missing lockfile ${LOCK_PATH}`);
const lock = JSON.parse(readFileSync(LOCK_PATH, "utf8"));
if (!lock.files?.length || !lock.signingKeySpkiB64 || !lock.destDir) {
  die(2, "lockfile is missing files[] / signingKeySpkiB64 / destDir");
}

// ── 1. Resolve + stage the MIRA pack (proprietary; local pinned release only) ──
// Not public, so never downloaded. Absent → skip it and continue with the public
// pack (unless --require). `releaseDir` also anchors the local public-dir guess.
const releaseDir =
  posArgs[0] || process.env.LIVING_AVATAR_RELEASE_DIR || DEFAULT_DEV_RELEASE;
let miraStaged = [];
if (existsSync(releaseDir)) {
  miraStaged = verifyAndStage(releaseDir, lock, {
    manifestName: "release-manifest.json",
    sigName: "release-manifest.sig",
    pubName: "signing.pub",
  });
} else {
  const msg = `MIRA pack release dir not found: ${releaseDir}`;
  if (require_) die(2, msg);
  console.warn(
    `vendor-living-avatar: ${msg}\n` +
      "  → MIRA's head will be absent from this dev vendor; continuing with the package.\n" +
      "  → set LIVING_AVATAR_RELEASE_DIR or pass the release dir to include MIRA.",
  );
}

// ── 2. Resolve + stage the public samples + host (download if not local) ───────
// The public pack (samples, host, SDK) is a signed GitHub release; when it is not
// present locally it is downloaded (decision (a)) and verified against the SAME
// pinned key + hashes. Soft-skip on failure unless --require.
let samplesStaged = [];
let samplesLock = null;
let samplesCleanup = null;
if (existsSync(SAMPLES_LOCK_PATH)) {
  samplesLock = JSON.parse(readFileSync(SAMPLES_LOCK_PATH, "utf8"));
  const localGuess = pathResolve(releaseDir, `../public/${samplesLock.version}`);
  try {
    const pub = await resolveOrDownloadPublic(
      samplesLock, samplesLock.version, localGuess, forceDownload,
    );
    samplesCleanup = pub.cleanup || null;
    samplesStaged = verifyAndStage(pub.dir, samplesLock, {
      manifestName: samplesLock.manifestName,
      sigName: samplesLock.sigName,
      pubName: samplesLock.pubName,
      stripPrefix: samplesLock.stripPrefix || "",
    });
  } catch (e) {
    if (require_) die(1, `public sample characters: ${e.message}`);
    console.warn(
      `vendor-living-avatar: could not obtain the public pack (${e.message}) — ` +
        "the avatar picker will offer MIRA only (if present).",
    );
  }
}

if (!miraStaged.length && !samplesStaged.length) {
  const msg =
    "neither the MIRA pack nor the public pack could be vendored — " +
    "the Living Avatar feature stays unavailable until vendored.";
  if (require_) die(2, msg);
  console.warn(`vendor-living-avatar: ${msg}`);
  if (samplesCleanup) rmSync(samplesCleanup, { recursive: true, force: true });
  process.exit(0);
}

// ── 3. Build the merged catalog the web UI reads ──────────────────────────────
// MIRA (branded, has an SVG facial layer) + the public samples (pure-3D). Paths
// are relative to the vendored base dir (destDir).
const suffix = (files, s) => files.find((f) => f.dest.endsWith(s))?.dest;
let catalogCharacters = [];
if (miraStaged.length) {
  const miraEntry = {
    id: "mira",
    name: "MIRA",
    manifest: suffix(miraStaged, "character/manifest.json"),
    glb: miraStaged.find((f) => f.dest.endsWith(".glb") && f.dest.startsWith("character/"))?.dest,
    svgManifest: suffix(miraStaged, "character/svg-manifest.json"),
  };
  if (!miraEntry.manifest || !miraEntry.glb) {
    die(1, "could not locate MIRA's manifest/glb in the staged files for the catalog");
  }
  catalogCharacters.push(miraEntry);
}
const indexStaged = samplesStaged.find((f) => f.dest === "characters/index.json");
if (indexStaged) {
  const index = JSON.parse(indexStaged.buf.toString("utf8"));
  for (const c of index) {
    // index.json paths are already rooted at "characters/…" (== vendored path).
    if (!samplesStaged.some((f) => f.dest === c.glb)) {
      die(1, `catalog: sample '${c.id}' glb ${c.glb} is not a verified staged file`);
    }
    catalogCharacters.push({ id: c.id, name: c.name, manifest: c.manifest, glb: c.glb });
  }
}
// Only MIRA carries an `svgManifest` (its 2D facial layer). The sample characters
// bring their own style in their manifest (`x-style`) and the public host's
// renderer honours it — they must NOT be handed MIRA's svg (that overlaid MIRA's
// face on every head). So samples have no `svgManifest` and the panel passes none.
const defaultId = catalogCharacters.some((c) => c.id === "mira")
  ? "mira"
  : (catalogCharacters[0]?.id ?? "mira");
const catalog = { version: lock.version, default: defaultId, characters: catalogCharacters };

// ── 4. Copy everything into a clean destDir (git-ignored) ─────────────────────
const destRoot = join(REPO, lock.destDir);
rmSync(destRoot, { recursive: true, force: true });
const allStaged = [...miraStaged, ...samplesStaged];
for (const { dest, buf } of allStaged) {
  const out = join(destRoot, dest);
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, buf);
}
writeFileSync(join(destRoot, "catalog.json"), JSON.stringify(catalog, null, 2) + "\n");

// ── 5. Re-verify what we wrote (belt and suspenders) ──────────────────────────
for (const { dest, sha256, bytes } of allStaged) {
  const out = join(destRoot, dest);
  if (sha256hex(readFileSync(out)) !== sha256 || statSync(out).size !== bytes) {
    die(1, `post-copy verification failed for ${dest}`);
  }
}

// Clean up a downloaded+extracted temp release, if any (buffers are in memory).
if (samplesCleanup) rmSync(samplesCleanup, { recursive: true, force: true });

const sampleCount = catalogCharacters.filter((c) => c.id !== "mira").length;
console.log(
  `vendor-living-avatar: OK — ${lock.name} ${lock.version}: signatures valid, ` +
    `${miraStaged.length} MIRA file(s) + ${samplesStaged.length} sample file(s) ` +
    `(${sampleCount} sample character(s)) verified and copied to ${lock.destDir}/; ` +
    `catalog has ${catalogCharacters.length} character(s)` +
    `${miraStaged.length ? "" : " (MIRA head absent — public pack only)"}.`,
);
