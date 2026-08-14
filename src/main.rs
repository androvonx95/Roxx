//! roxx: A memory-safe, GNU-free package manager for a custom Linux distribution.
//!
//! Uses pubgrub for dependency resolution, reqwest for HTTP downloads,
//! serde_json for registry parsing, and zstd+tar for extraction.
//!
//! Packages are static binaries compressed as .tar.zst archives.
//! Extraction is atomic: files are unpacked to a temporary directory
//! on the same filesystem as /bin, then moved via rename(2).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use pubgrub::range::Range;
use pubgrub::solver::{resolve, Dependencies, DependencyProvider};
use pubgrub::type_aliases::Map as PubgrubMap;
use pubgrub::version::SemanticVersion;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default URL for the package registry JSON file hosted on GitHub.
const DEFAULT_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/example/linux-packages/main/packages.json";

/// Directory where the package manager stores its state.
const DATA_DIR: &str = "/var/lib/roxx";

/// Path to the installed-packages database (JSON).
const INSTALLED_DB: &str = "/var/lib/roxx/installed.json";

/// Path to the locally cached copy of the registry.
const REGISTRY_CACHE: &str = "/var/lib/roxx/registry.json";

/// Default target directory for installed binaries.
const DEFAULT_BIN_DIR: &str = "/bin";

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(name = "roxx")]
#[command(about = "A memory-safe, GNU-free package manager")]
struct Cli {
    /// URL of the package registry JSON file.
    #[arg(long, default_value = DEFAULT_REGISTRY_URL)]
    registry: String,

    /// Target binary directory for installations.
    #[arg(long, default_value = DEFAULT_BIN_DIR)]
    bin_dir: String,

    /// Skip the cached registry; always fetch a fresh copy.
    #[arg(long)]
    no_cache: bool,

    /// Dry-run: resolve dependencies and print what would be installed,
    /// but do not make any changes to the system.
    #[arg(long)]
    dry_run: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install a package and all of its dependencies.
    Install {
        /// Package name with an optional version constraint
        /// (e.g. "bash" or "bash>=5.0.0").
        package: String,
    },
    /// Remove an installed package.
    Remove {
        /// Name of the package to remove.
        package: String,
    },
    /// List every installed package and its version.
    List,
    /// Download the latest registry and cache it locally.
    Update,
}

// ---------------------------------------------------------------------------
// Registry data structures (matching the GitHub-hosted JSON)
// ---------------------------------------------------------------------------

/// Top-level registry document.
#[derive(Debug, Clone, Deserialize)]
struct Registry {
    packages: HashMap<String, PackageEntry>,
}

/// All available versions of a single package.
#[derive(Debug, Clone, Deserialize)]
struct PackageEntry {
    versions: HashMap<String, VersionInfo>,
}

/// Metadata for one specific version of a package.
#[derive(Debug, Clone, Deserialize)]
struct VersionInfo {
    /// Map of dependency name → version constraint string (e.g. ">=1.0.0").
    #[serde(default)]
    dependencies: HashMap<String, String>,

    /// Direct-download URL for the .tar.zst archive.
    url: String,

    /// Optional SHA-256 hex digest for integrity verification.
    #[serde(default)]
    sha256: Option<String>,
}

// ---------------------------------------------------------------------------
// Installed-package database
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledDb {
    packages: HashMap<String, InstalledPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledPackage {
    version: String,
    /// Absolute paths of every file that belongs to this package.
    files: Vec<String>,
}

// ---------------------------------------------------------------------------
// Pubgrub newtype for package identifiers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PackageName(String);

impl Display for PackageName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// Version helpers
// ---------------------------------------------------------------------------

/// Parse a version string such as `"1.2.3"` or `"v2.0.0"` into pubgrub's
/// `SemanticVersion`.  The optional leading `v` is stripped automatically.
fn parse_semver(s: &str) -> Result<SemanticVersion> {
    let s = s.trim().strip_prefix('v').unwrap_or(s);
    s.parse::<SemanticVersion>()
        .with_context(|| format!("invalid version string: '{s}'"))
}

/// Parse a version-constraint string into a `Range<SemanticVersion>`.
///
/// Supported forms:
/// - `"*"` or empty  → any version
/// - `"1.0.0"`       → exactly 1.0.0
/// - `">=1.0.0"`     → 1.0.0 or higher
/// - `">=1.0.0, <2.0.0"` (or without the comma) → bounded range
fn parse_version_constraint(s: &str) -> Result<Range<SemanticVersion>> {
    let s = s.trim();
    if s.is_empty() || s == "*" {
        return Ok(Range::any());
    }

    // Bounded range: ">=1.0.0, <2.0.0"  or  ">=1.0.0 <2.0.0"
    if (s.contains(',') || s.contains(" <")) && s.contains(">=") {
        let parts: Vec<&str> = if s.contains(',') {
            s.split(',').map(|p| p.trim()).collect()
        } else {
            s.split_whitespace().collect()
        };

        let mut lower: Option<SemanticVersion> = None;
        let mut upper: Option<SemanticVersion> = None;

        for part in &parts {
            if let Some(ver) = part.strip_prefix(">=") {
                lower = Some(parse_semver(ver.trim())?);
            } else if let Some(ver) = part.strip_prefix('<') {
                upper = Some(parse_semver(ver.trim())?);
            }
        }

        match (lower, upper) {
            (Some(lo), Some(hi)) => return Ok(Range::between(lo, hi)),
            (Some(lo), None) => return Ok(Range::exact(lo.clone()).union(&Range::higher_than(lo))),
            _ => {}
        }
    }

    // ">=version"
    if let Some(ver) = s.strip_prefix(">=") {
        let v = parse_semver(ver.trim())?;
        return Ok(Range::exact(v.clone()).union(&Range::higher_than(v)));
    }

    // "<version"
    if let Some(ver) = s.strip_prefix('<') {
        let v = parse_semver(ver.trim())?;
        return Ok(Range::strictly_lower_than(v));
    }

    // Assume bare version
    let v = parse_semver(s)?;
    Ok(Range::exact(v))
}

/// Split a command-line argument like `"bash>=5.0.0"` into a package name
/// and a version range.  If no constraint is present the range is `any()`.
fn parse_package_arg(s: &str) -> (String, Range<SemanticVersion>) {
    for (i, c) in s.char_indices() {
        if matches!(c, '>' | '<' | '=' | '~' | '^') {
            if i > 0 {
                let name = s[..i].to_string();
                let constraint = &s[i..];
                let range = parse_version_constraint(constraint).unwrap_or_else(|e| {
                    eprintln!(
                        "Warning: invalid version constraint '{}': {} – using 'any'",
                        constraint, e
                    );
                    Range::any()
                });
                return (name, range);
            }
        }
    }
    (s.to_string(), Range::any())
}

// ---------------------------------------------------------------------------
// Pubgrub DependencyProvider
// ---------------------------------------------------------------------------

struct RegistryDependencyProvider {
    registry: Registry,
}

impl RegistryDependencyProvider {
    fn new(registry: Registry) -> Self {
        Self { registry }
    }

    /// Return every version of `package` known to the registry, sorted
    /// highest-first so that `choose_package_version` can pick the best match.
    fn available_versions(&self, package: &PackageName) -> Vec<SemanticVersion> {
        let mut versions: Vec<SemanticVersion> = self
            .registry
            .packages
            .get(&package.0)
            .map(|entry| {
                entry
                    .versions
                    .keys()
                    .filter_map(|v| parse_semver(v).ok())
                    .collect()
            })
            .unwrap_or_default();
        versions.sort_by(|a, b| b.cmp(a)); // descending
        versions
    }
}

impl DependencyProvider<PackageName, SemanticVersion> for RegistryDependencyProvider {
    fn choose_package_version<T: Borrow<PackageName>, U: Borrow<Range<SemanticVersion>>>(
        &self,
        potential_packages: impl Iterator<Item = (T, U)>,
    ) -> std::result::Result<(T, Option<SemanticVersion>), Box<dyn std::error::Error>> {
        // Collect all candidates so we can apply the "fewest versions" heuristic.
        let candidates: Vec<(T, U)> = potential_packages.collect();

        // Pick the package with the fewest available versions that match the range,
        // and within that package, pick the highest matching version.
        let best = candidates
            .into_iter()
            .filter_map(|(pkg, range)| {
                let range = range.borrow();
                let matching: Vec<SemanticVersion> = self
                    .available_versions(pkg.borrow())
                    .into_iter()
                    .filter(|v| range.contains(v))
                    .collect();
                if matching.is_empty() {
                    None
                } else {
                    let count = matching.len();
                    let best_version = matching.into_iter().max().unwrap();
                    Some((pkg, best_version, count))
                }
            })
            .min_by_key(|(_, _, count)| *count);

        match best {
            Some((pkg, version, _)) => Ok((pkg, Some(version))),
            None => {
                // If no candidate matched, return the first package with None
                // to let the solver report the conflict.
                Err("no matching version found".into())
            }
        }
    }

    fn get_dependencies(
        &self,
        package: &PackageName,
        version: &SemanticVersion,
    ) -> std::result::Result<
        Dependencies<PackageName, SemanticVersion>,
        Box<dyn std::error::Error>,
    > {
        let ver_str = format!("{version}");

        let entry = self
            .registry
            .packages
            .get(&package.0)
            .ok_or_else(|| anyhow!("package '{}' not found in registry", package.0))?;

        let info = entry
            .versions
            .get(&ver_str)
            .ok_or_else(|| {
                anyhow!(
                    "version '{}' of package '{}' not found in registry",
                    ver_str,
                    package.0
                )
            })?;

        let mut deps: PubgrubMap<PackageName, Range<SemanticVersion>> = PubgrubMap::default();
        for (dep_name, constraint_str) in &info.dependencies {
            let range = parse_version_constraint(constraint_str).map_err(|e| {
                anyhow!(
                    "invalid constraint '{}' for dependency '{}' of '{}': {}",
                    constraint_str,
                    dep_name,
                    package.0,
                    e
                )
            })?;
            deps.insert(PackageName(dep_name.clone()), range);
        }
        Ok(Dependencies::Known(deps))
    }
}

// ---------------------------------------------------------------------------
// Registry loading & caching
// ---------------------------------------------------------------------------

/// Return the registry, preferring the local cache unless `no_cache` is set
/// or the cache does not exist yet.
fn load_registry(url: &str, no_cache: bool) -> Result<Registry> {
    let cache_path = Path::new(REGISTRY_CACHE);

    if !no_cache && cache_path.exists() {
        eprintln!("Using cached registry ({})", cache_path.display());
        let data = fs::read_to_string(cache_path)
            .with_context(|| format!("failed to read {}", cache_path.display()))?;
        return serde_json::from_str(&data).context("failed to parse cached registry");
    }

    fetch_registry(url)
}

/// Download the registry JSON from `url`, cache it, and return it.
fn fetch_registry(url: &str) -> Result<Registry> {
    eprintln!("Fetching registry from {url} …");
    let client = reqwest::blocking::Client::new();
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("failed to download registry from {url}"))?;

    if !response.status().is_success() {
        return Err(anyhow!(
            "registry download returned HTTP {}",
            response.status()
        ));
    }

    let body = response.text().context("failed to read registry body")?;
    let registry: Registry =
        serde_json::from_str(&body).context("failed to parse registry JSON")?;

    // Persist to local cache (best-effort).
    if let Err(e) = save_registry_cache(&body) {
        eprintln!("Warning: could not cache registry: {e}");
    }

    Ok(registry)
}

/// Write the raw registry JSON into the cache file.
fn save_registry_cache(data: &str) -> Result<()> {
    ensure_data_dir()?;
    fs::write(REGISTRY_CACHE, data)
        .with_context(|| format!("failed to write registry cache to {REGISTRY_CACHE}"))?;
    eprintln!("Registry cached at {REGISTRY_CACHE}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Installed-package database helpers
// ---------------------------------------------------------------------------

/// Create the data directory (idempotent).
fn ensure_data_dir() -> Result<()> {
    fs::create_dir_all(DATA_DIR).with_context(|| format!("cannot create {DATA_DIR}"))
}

/// Load the installed-package database, returning an empty one if the file
/// does not exist yet.
fn load_installed() -> Result<InstalledDb> {
    let path = Path::new(INSTALLED_DB);
    if !path.exists() {
        return Ok(InstalledDb {
            packages: HashMap::new(),
        });
    }
    let data = fs::read_to_string(path)
        .with_context(|| format!("failed to read {INSTALLED_DB}"))?;
    serde_json::from_str(&data).context("failed to parse installed database")
}

/// Atomically write the installed-package database by writing to a temporary
/// file first, then renaming it over the real path.
fn save_installed(db: &InstalledDb) -> Result<()> {
    ensure_data_dir()?;
    let json = serde_json::to_string_pretty(db)
        .context("failed to serialise installed database")?;

    let dir = Path::new(DATA_DIR);
    let tmp = tempfile::NamedTempFile::new_in(dir)
        .context("failed to create temporary file for installed database")?;
    fs::write(tmp.path(), &json).context("failed to write installed database")?;
    tmp.persist(INSTALLED_DB)
        .map_err(|e| anyhow!("failed to persist installed database: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Network download
// ---------------------------------------------------------------------------

/// Download a file from `url` and save it to `dest`.
fn download_file(url: &str, dest: &Path) -> Result<()> {
    eprintln!("  downloading {url} …");
    let client = reqwest::blocking::Client::new();
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("download failed: {url}"))?;

    if !response.status().is_success() {
        return Err(anyhow!("download returned HTTP {}", response.status()));
    }

    let mut file = fs::File::create(dest)
        .with_context(|| format!("cannot create {}", dest.display()))?;
    response
        .copy_to(&mut file)
        .with_context(|| format!("failed to write download to {}", dest.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic extraction
// ---------------------------------------------------------------------------

/// Recursively collect every regular file under `dir`.
fn find_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)
        .with_context(|| format!("cannot read directory {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            files.push(path);
        } else if path.is_dir() {
            files.extend(find_files(&path)?);
        }
    }
    Ok(files)
}

/// Extract a `.tar.zst` archive into `bin_dir` atomically.
///
/// 1. A temporary directory is created **inside** `bin_dir` so that the
///    subsequent `rename(2)` calls are guaranteed to be on the same
///    filesystem (and therefore atomic).
/// 2. The archive is decompressed and unpacked into the temporary directory.
/// 3. Every regular file found in the temporary directory is moved into
///    `bin_dir` (preserving any relative sub-paths).
/// 4. The temporary directory is cleaned up automatically on drop.
///
/// Returns the list of absolute paths that were installed.
fn extract_atomic(archive_path: &Path, bin_dir: &Path) -> Result<Vec<String>> {
    // Create the temp directory on the same filesystem as bin_dir so that
    // rename(2) is atomic.
    let tmp_dir = tempfile::tempdir_in(bin_dir)
        .with_context(|| format!("cannot create temp dir inside {}", bin_dir.display()))?;

    eprintln!("  extracting …");

    let file = fs::File::open(archive_path)
        .with_context(|| format!("cannot open archive {}", archive_path.display()))?;
    let decoder =
        zstd::Decoder::new(file).context("failed to create zstd decoder")?;
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(tmp_dir.path())
        .context("failed to extract archive")?;

    let extracted = find_files(tmp_dir.path())?;
    if extracted.is_empty() {
        return Err(anyhow!("archive contained no files"));
    }

    let mut installed = Vec::with_capacity(extracted.len());

    for src in &extracted {
        let rel = src
            .strip_prefix(tmp_dir.path())
            .context("cannot compute relative path")?;
        let dest = bin_dir.join(rel);

        // Ensure parent directories exist (e.g. bin_dir/usr/bin).
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }

        eprintln!("    installing {} …", rel.display());
        fs::rename(src, &dest).with_context(|| {
            format!("failed to move {} → {}", src.display(), dest.display())
        })?;

        installed.push(dest.display().to_string());
    }

    // tmp_dir is dropped here → temporary directory cleaned up.
    Ok(installed)
}

// ---------------------------------------------------------------------------
// Subcommand handlers
// ---------------------------------------------------------------------------

fn cmd_install(
    package_arg: &str,
    registry_url: &str,
    bin_dir: &str,
    no_cache: bool,
    dry_run: bool,
) -> Result<()> {
    let (pkg_name, version_range) = parse_package_arg(package_arg);

    eprintln!("Resolving {pkg_name} …");

    // ---- load registry & installed db --------------------------------
    let registry = load_registry(registry_url, no_cache)?;
    let mut installed_db = load_installed()?;

    // ---- pick a concrete version for the root package ----------------
    // The pubgrub `resolve` function takes a concrete version for the root
    // package, not a range.  We pick the best version that satisfies the
    // user's constraint ourselves.
    let provider = RegistryDependencyProvider::new(registry.clone());
    let available = provider.available_versions(&PackageName(pkg_name.clone()));
    let root_version = available
        .iter()
        .find(|v| version_range.contains(v))
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "no version of '{}' satisfies the constraint",
                pkg_name
            )
        })?;

    // ---- resolve -----------------------------------------------------
    let solution = resolve(&provider, PackageName(pkg_name.clone()), root_version)
        .map_err(|e| anyhow!("dependency resolution failed: {e}"))?;

    eprintln!("\nResolution result:");
    for (pkg, ver) in &solution {
        let status = if installed_db.packages.contains_key(&pkg.0) {
            "(already installed)"
        } else {
            "(will install)"
        };
        eprintln!("  {pkg} {ver}  {status}");
    }

    if dry_run {
        eprintln!("\nDry-run complete – no changes made.");
        return Ok(());
    }

    // ---- install each resolved package -------------------------------
    let bin_path = Path::new(bin_dir);
    // Ensure the target directory exists.
    fs::create_dir_all(bin_path)
        .with_context(|| format!("cannot create binary directory {bin_dir}"))?;

    for (pkg, ver) in &solution {
        let ver_str = format!("{ver}");

        // Skip if the exact version is already installed.
        if let Some(installed) = installed_db.packages.get(&pkg.0) {
            if installed.version == ver_str {
                eprintln!("\nSkipping {pkg} {ver_str} (already installed)");
                continue;
            }
            eprintln!(
                "\nUpgrading {pkg} from {} to {ver_str} …",
                installed.version
            );
        } else {
            eprintln!("\nInstalling {pkg} {ver_str} …");
        }

        // Look up the download URL in the registry.
        let entry = registry
            .packages
            .get(&pkg.0)
            .ok_or_else(|| anyhow!("package '{}' disappeared from registry", pkg.0))?;
        let info = entry
            .versions
            .get(&ver_str)
            .ok_or_else(|| {
                anyhow!(
                    "version '{}' of '{}' not found in registry",
                    ver_str,
                    pkg.0
                )
            })?;

        // Download to a temporary file.
        let tmp_archive = tempfile::NamedTempFile::new()
            .context("cannot create temp file for download")?;
        download_file(&info.url, tmp_archive.path())?;

        // Optional SHA-256 verification.
        if let Some(ref expected) = info.sha256 {
            eprintln!("  verifying checksum …");
            let data = fs::read(tmp_archive.path())
                .context("cannot read archive for checksumming")?;
            use sha2::Digest;
            let mut hasher = sha2::Sha256::new();
            hasher.update(&data);
            let actual = hex::encode(hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(anyhow!(
                    "checksum mismatch for {pkg} {ver_str}\n  expected: {expected}\n  actual:   {actual}"
                ));
            }
            eprintln!("  checksum OK");
        }

        // Atomic extraction.
        let files = extract_atomic(tmp_archive.path(), bin_path)?;

        // Record in the installed database.
        installed_db.packages.insert(
            pkg.0.clone(),
            InstalledPackage {
                version: ver_str,
                files,
            },
        );
    }

    // Persist the updated database.
    save_installed(&installed_db)?;
    eprintln!("\nDone.");
    Ok(())
}

fn cmd_remove(package: &str, _bin_dir: &str) -> Result<()> {
    let mut installed_db = load_installed()?;

    let pkg = installed_db
        .packages
        .remove(package)
        .ok_or_else(|| anyhow!("package '{package}' is not installed"))?;

    eprintln!("Removing {package} {} …", pkg.version);

    for file_path in &pkg.files {
        let path = Path::new(file_path);
        if path.exists() {
            fs::remove_file(path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
            eprintln!("  removed {}", path.display());
        } else {
            eprintln!("  (already missing: {})", path.display());
        }
    }

    save_installed(&installed_db)?;
    eprintln!("'{package}' removed.");
    Ok(())
}

fn cmd_list() -> Result<()> {
    let db = load_installed()?;
    if db.packages.is_empty() {
        eprintln!("No packages installed.");
        return Ok(());
    }

    let mut names: Vec<_> = db.packages.keys().collect();
    names.sort();

    eprintln!("Installed packages:");
    for name in names {
        let info = &db.packages[name];
        eprintln!("  {name}  {ver}", ver = info.version);
    }
    Ok(())
}

fn cmd_update(registry_url: &str) -> Result<()> {
    let registry = fetch_registry(registry_url)?;
    eprintln!(
        "Registry updated – {} package(s) available.",
        registry.packages.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    let cli = Cli::parse();

    match &cli.command {
        Command::Install { package } => cmd_install(
            package,
            &cli.registry,
            &cli.bin_dir,
            cli.no_cache,
            cli.dry_run,
        ),
        Command::Remove { package } => cmd_remove(package, &cli.bin_dir),
        Command::List => cmd_list(),
        Command::Update => cmd_update(&cli.registry),
    }
}