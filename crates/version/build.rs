use std::{env, error::Error};
use vergen::{BuildBuilder, CargoBuilder, Emitter};
use vergen_git2::Git2Builder;

fn main() -> Result<(), Box<dyn Error>> {
    let mut emitter = Emitter::default();

    let build_builder = BuildBuilder::default().build_timestamp(true).build()?;
    emitter.add_instructions(&build_builder)?;

    let cargo_builder = CargoBuilder::default().features(true).target_triple(true).build()?;
    emitter.add_instructions(&cargo_builder)?;

    let git_builder =
        Git2Builder::default().describe(false, true, None).dirty(true).sha(false).build()?;
    emitter.add_instructions(&git_builder)?;

    emitter.emit_and_set()?;

    let sha = env::var("VERGEN_GIT_SHA")?;
    let sha_short = &sha[0..8];

    let is_dirty = env::var("VERGEN_GIT_DIRTY")? == "true";
    let not_on_tag = env::var("VERGEN_GIT_DESCRIBE")?.ends_with(&format!("-g{sha_short}"));
    let version_suffix = if is_dirty || not_on_tag { "-dev" } else { "" };
    println!("cargo:rustc-env=RETH_VERSION_SUFFIX={version_suffix}");

    // Set short SHA
    println!("cargo:rustc-env=VERGEN_GIT_SHA_SHORT={}", &sha[..8]);

    // Set the build profile
    let out_dir = env::var("OUT_DIR").unwrap();
    let profile = out_dir.rsplit(std::path::MAIN_SEPARATOR).nth(3).unwrap();
    println!("cargo:rustc-env=RETH_BUILD_PROFILE={profile}");

    // Set formatted version strings. `XLAYER_RETH_VERSION` (build-time env var, e.g.
    // `v0.0.8.1-main`) overrides the displayed version verbatim, since such a value is not valid
    // semver and cannot live in `Cargo.toml`. Unset or empty keeps the `Cargo.toml` version.
    println!("cargo:rerun-if-env-changed=XLAYER_RETH_VERSION");
    let (pkg_version, version_suffix) = match env::var("XLAYER_RETH_VERSION") {
        Ok(v) if !v.trim().is_empty() => (v.trim().to_owned(), ""),
        _ => (env!("CARGO_PKG_VERSION").to_owned(), version_suffix),
    };

    println!("cargo:rustc-env=RETH_SHORT_VERSION={pkg_version}{version_suffix} ({sha_short})");

    println!(
        "cargo:rustc-env=RETH_LONG_VERSION_0=Version: {pkg_version}{version_suffix} ({sha_short})"
    );
    println!(
        "cargo:rustc-env=RETH_LONG_VERSION_1=Build Timestamp: {}",
        env::var("VERGEN_BUILD_TIMESTAMP")?
    );
    println!(
        "cargo:rustc-env=RETH_LONG_VERSION_2=Build Features: {}",
        env::var("VERGEN_CARGO_FEATURES")?
    );
    println!("cargo:rustc-env=RETH_LONG_VERSION_3=Build Profile: {profile}");

    Ok(())
}
