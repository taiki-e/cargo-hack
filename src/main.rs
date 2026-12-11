// SPDX-License-Identifier: Apache-2.0 OR MIT

#![forbid(unsafe_code)]

#[macro_use]
mod term;

#[macro_use]
mod process;

mod cargo;
mod cli;
mod context;
mod features;
mod fs;
mod manifest;
mod metadata;
mod restore;
mod rustup;
mod version;

use std::{
    collections::{BTreeMap, HashSet},
    env,
    ffi::OsString,
    fmt::{self, Write as _},
    process::ExitCode,
    str::FromStr,
};

use anyhow::{Error, Result, bail, format_err};

use crate::{
    cargo::match_pkg_spec,
    cli::WorkspaceBehavior,
    context::Context,
    features::Feature,
    metadata::PackageId,
    process::ProcessBuilder,
    rustup::Rustup,
    version::{MaybeVersion, Version, VersionRange},
};

fn main() -> ExitCode {
    term::init_coloring();
    if let Err(e) = try_main() {
        error!("{e:#}");
    }
    if term::error() || term::warn() && env::var_os("CARGO_HACK_DENY_WARNINGS").is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn try_main() -> Result<()> {
    let cargo = env::var_os("CARGO_HACK_CARGO_SRC")
        .unwrap_or_else(|| env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo")));
    let Some(args) = cli::Args::parse(&cargo)? else { return Ok(()) };
    let cx = &Context::new(args, cargo)?;

    manifest::with(cx, || {
        if cx.subcommand.is_none() {
            return Ok(());
        }

        let packages = determine_package_list(cx)?;
        let mut progress = Progress::default();
        let mut keep_going = KeepGoing::default();
        if let Some(range) = cx.version_range {
            let mut versions = BTreeMap::new();
            let steps = rustup::version_range(range, cx.version_step, &packages, cx)?;
            let mut workspace_msrv = None;
            for pkg in packages {
                let msrv = cx
                    .rust_version(pkg.id)
                    .map(str::parse::<Version>)
                    .transpose()?
                    .map(Version::strip_patch);
                match cx.workspace_behavior {
                    WorkspaceBehavior::Default => {}
                    WorkspaceBehavior::Cargo => {
                        if let Some(workspace_msrv) = workspace_msrv {
                            if msrv != workspace_msrv {
                                bail!(
                                    "currently only single MSRV is supported by --workspace-behavior=cargo; consider using --package or --exclude to run per MSRV"
                                )
                            }
                        } else {
                            workspace_msrv = Some(msrv);
                        }
                    }
                }
                if range == VersionRange::msrv() {
                    let msrv = msrv.ok_or_else(|| {
                        format_err!(
                            "no rust-version field in {0}'s Cargo.toml is specified; consider setting rust-version field or excluding {0}",
                            cx.packages(pkg.id).name
                        )
                    })?;
                    versions.entry(msrv).or_insert_with(Vec::new).push(pkg);
                } else {
                    let mut seen = false;
                    for cargo_version in &steps {
                        if msrv.is_some() && Some(*cargo_version) < msrv {
                            continue;
                        }
                        if !seen {
                            if range.start_inclusive == MaybeVersion::Msrv
                                && Some(*cargo_version) != msrv
                            {
                                if let Some(msrv) = msrv {
                                    versions.entry(msrv).or_insert_with(Vec::new).push(pkg.clone());
                                }
                            }
                            seen = true;
                        }
                        versions.entry(*cargo_version).or_insert_with(Vec::new).push(pkg.clone());
                    }
                    if !seen {
                        let package = cx.packages(pkg.id);
                        let name = &package.name;
                        let msrv = msrv.expect("always `seen` if no msrv");
                        warn!(
                            "skipping {name}, rust-version ({msrv}) is not in specified range ({range})"
                        );
                    }
                }
            }
            let versions = versions; // make immutable
            if versions.is_empty() {
                // TODO: emit warning
                return Ok(());
            }

            for (cargo_version, packages) in &versions {
                match cx.workspace_behavior {
                    WorkspaceBehavior::Default => {
                        for package in packages {
                            if cx.target.is_empty() || cargo_version.minor >= 64 {
                                progress.total += package.feature_count;
                            } else {
                                progress.total += package.feature_count * cx.target.len();
                            }
                        }
                    }
                    WorkspaceBehavior::Cargo => {
                        if cx.target.is_empty() || cargo_version.minor >= 64 {
                            progress.total += 1;
                        } else {
                            progress.total += cx.target.len();
                        }
                    }
                }
            }

            // First, generate the lockfile using the oldest cargo specified.
            // https://github.com/taiki-e/cargo-hack/issues/105
            // For now, only generate lockfile if min version is pre-1.60.
            // (If future cargo introduces compatibility issues, the number of
            // versions requiring generate-lockfile will probably increase.)
            // https://github.com/taiki-e/cargo-hack/issues/234#issuecomment-2028517197
            let mut generate_lockfile =
                !cx.locked && versions.first_key_value().unwrap().0.minor < 60;
            // Cargo 1.84 introduced MSRV-aware resolution. If configured, use the
            // calling Cargo to resolve before the older toolchain sees the lockfile.
            if !generate_lockfile
                && range == VersionRange::msrv()
                && !cx.locked
                && cx.cargo_version >= 84
                && versions.first_key_value().unwrap().0.minor < 84
                && !cx.workspace_root().join("Cargo.lock").exists()
                && !cx.leading_args.iter().any(|arg| {
                    // Do not guess the effective configuration or output path
                    // when the Cargo invocation has explicit overrides.
                    arg == "--frozen"
                        || arg == "--config"
                        || arg.starts_with("--config=")
                        || arg == "--lockfile-path"
                        || arg.starts_with("--lockfile-path=")
                })
                && msrv_resolver_fallback(cx)?
            {
                let mut line = cx.cargo();
                line.arg("generate-lockfile");
                if let Some(path) = &cx.manifest_path {
                    line.arg("--manifest-path").arg(path);
                }
                if cx.leading_args.iter().any(|arg| arg == "--offline") {
                    line.arg("--offline");
                }
                if cx.print_command_list {
                    print_command(line);
                } else {
                    line.run_with_output()?;
                }
            }

            // Workaround for spurious "failed to select a version" error.
            // (This does not work around the underlying cargo bug: https://github.com/rust-lang/cargo/issues/10623)
            let mut regenerate_lockfile_on_51_or_up = false;
            for (cargo_version, packages) in versions {
                let res = versioned_cargo_exec_on_packages(
                    cx,
                    &packages,
                    cargo_version.minor,
                    &mut progress,
                    &mut keep_going,
                    &mut generate_lockfile,
                    &mut regenerate_lockfile_on_51_or_up,
                );
                if cx.clean_toolchain_per_version {
                    let line = cmd!(
                        "rustup",
                        "toolchain",
                        "uninstall",
                        format!("1.{}", cargo_version.minor),
                    );
                    if cx.print_command_list {
                        print_command(line);
                    } else {
                        let _guard = cx.log_group.print(&format!("running {line}"));
                        if let Err(e) = line.run() {
                            if res.is_ok() {
                                return Err(e);
                            }
                            // Preserve the original command error if cleanup also fails.
                            error!("{e:#}");
                        }
                    }
                }
                res?;
            }
        } else {
            match cx.workspace_behavior {
                WorkspaceBehavior::Default => {
                    let total = packages.iter().map(|p| p.feature_count).sum();
                    progress.total = total;
                }
                WorkspaceBehavior::Cargo => {
                    progress.total = 1;
                }
            }
            default_cargo_exec_on_packages(cx, &packages, &mut progress, &mut keep_going)?;
        }
        if keep_going.count > 0 {
            eprintln!();
            error!("{keep_going}");
        }
        Ok(())
    })
}

#[derive(Default)]
struct Progress {
    total: usize,
    count: usize,
}

impl Progress {
    fn in_partition(&self, partition: &Partition) -> bool {
        let current_index = self.count / self.total.div_ceil(partition.count);
        current_index == partition.index
    }
}

#[derive(Clone)]
enum Kind<'a> {
    Normal,
    Each { features: Vec<&'a Feature> },
    Powerset { features: Vec<Vec<&'a Feature>> },
}

fn determine_kind(cx: &Context, id: PackageId, multiple_packages: bool) -> Option<PackageRuns<'_>> {
    assert!(cx.subcommand.is_some());
    if cx.ignore_private && cx.is_private(id) {
        info!("skipped running on private package `{}`", cx.name_verbose(id));
        return None;
    }
    if !cx.each_feature && !cx.feature_powerset {
        let feature_count = 1;
        let kind = Kind::Normal;
        return Some(PackageRuns { id, kind, feature_count });
    }

    let package = cx.packages(id);
    let pkg_features = cx.pkg_features(id);
    let filter = |&f: &&Feature| {
        !cx.exclude_features.iter().any(|s| f == s)
            && !cx.group_features.iter().any(|g| g.matches(f.name()))
    };
    let features = if cx.include_features.is_empty() {
        // TODO
        if !multiple_packages {
            for name in &cx.exclude_features {
                if !pkg_features.contains(name) {
                    warn!("specified feature `{name}` not found in package `{}`", package.name);
                }
            }
        }

        let mut features: Vec<_> = pkg_features.normal().iter().filter(filter).collect();

        if let Some(opt_deps) = &cx.optional_deps {
            if opt_deps.len() == 1 && opt_deps[0].is_empty() {
                // --optional-deps=
            } else if !multiple_packages {
                // TODO
                for d in opt_deps {
                    if !pkg_features.optional_deps().iter().any(|f| f == d) {
                        warn!(
                            "specified optional dependency `{d}` not found in package `{}`",
                            package.name
                        );
                    }
                }
            }

            features.extend(pkg_features.optional_deps().iter().filter(|f| {
                filter(f) && (opt_deps.is_empty() || opt_deps.iter().any(|x| *f == x))
            }));
        }

        if cx.include_deps_features {
            features.extend(pkg_features.deps_features().iter().filter(filter));
        }

        if !cx.group_features.is_empty() {
            if cx.ignore_unknown_features {
                let all_valid_features: HashSet<_> = pkg_features
                    .normal()
                    .iter()
                    .chain(pkg_features.optional_deps())
                    .flat_map(Feature::as_group)
                    .map(String::as_str)
                    .collect();
                features.extend(cx.group_features.iter().filter(|&f| {
                    let all_valid =
                        f.as_group().iter().all(|f| all_valid_features.contains(f.as_str()));
                    if !all_valid {
                        info!(
                            "skipped applying group `{}` to {}",
                            f.as_group().join(","),
                            package.name
                        );
                    }
                    all_valid
                }));
            } else {
                features.extend(cx.group_features.iter());
            }
        }

        features
    } else {
        cx.include_features.iter().filter(filter).collect()
    };

    if cx.each_feature {
        if (pkg_features.normal().is_empty() && pkg_features.optional_deps().is_empty()
            || !cx.include_features.is_empty())
            && features.is_empty()
        {
            let feature_count = 1;
            let kind = Kind::Normal;
            Some(PackageRuns { id, kind, feature_count })
        } else {
            // See exec_on_package
            let feature_count = features.len()
                + (!cx.exclude_no_default_features) as usize
                + (!(cx.exclude_all_features
                    || pkg_features.optional_deps().is_empty() && pkg_features.normal().len() <= 1))
                    as usize;
            let kind = Kind::Each { features };
            Some(PackageRuns { id, kind, feature_count })
        }
    } else if cx.feature_powerset {
        let features = features::feature_powerset(
            features,
            cx.depth,
            &cx.at_least_one_of,
            &cx.mutually_exclusive_features,
            &package.features,
        );

        if (pkg_features.normal().is_empty() && pkg_features.optional_deps().is_empty()
            || !cx.include_features.is_empty())
            && features.is_empty()
        {
            let feature_count = 1;
            let kind = Kind::Normal;
            Some(PackageRuns { id, kind, feature_count })
        } else {
            // See exec_on_package
            let feature_count = features.len()
                + (!cx.exclude_no_default_features) as usize
                + (!(cx.exclude_all_features
                    || (pkg_features.optional_deps().is_empty()
                        || match &cx.optional_deps {
                            // Skip when all optional deps are already included in powerset
                            Some(opt_deps) => opt_deps.is_empty(),
                            None => false,
                        }))) as usize;
            let kind = Kind::Powerset { features };
            Some(PackageRuns { id, kind, feature_count })
        }
    } else {
        unreachable!()
    }
}

#[derive(Clone)]
struct PackageRuns<'a> {
    id: PackageId,
    kind: Kind<'a>,
    feature_count: usize,
}

fn determine_package_list(cx: &Context) -> Result<Vec<PackageRuns<'_>>> {
    for spec in &cx.exclude {
        if !cx.workspace_members().any(|&id| match_pkg_spec(cx.packages(id), spec).unwrap_or(false))
        {
            warn!(
                "excluded package(s) `{spec}` not found in workspace `{}`",
                cx.workspace_root().display()
            );
        }
    }
    Ok(if cx.workspace {
        let ids: Vec<_> = cx
            .workspace_members()
            .filter(|&&id| {
                !cx.exclude.iter().any(|e| match_pkg_spec(cx.packages(id), e).unwrap_or(false))
            })
            .collect();
        let multiple_packages = ids.len() > 1;
        ids.iter().filter_map(|&&id| determine_kind(cx, id, multiple_packages)).collect()
    } else if !cx.package.is_empty() {
        if let Some(spec) = cx.package.iter().find(|p| {
            !cx.workspace_members().any(|&id| match_pkg_spec(cx.packages(id), p).unwrap_or(false))
        }) {
            bail!("package ID specification `{spec}` matched no packages")
        }

        let ids: Vec<_> = cx
            .workspace_members()
            .filter(|&&id| {
                cx.package.iter().any(|p| match_pkg_spec(cx.packages(id), p).unwrap_or(false))
            })
            .filter(|&&id| {
                !cx.exclude.iter().any(|e| match_pkg_spec(cx.packages(id), e).unwrap_or(false))
            })
            .collect();
        let multiple_packages = ids.len() > 1;
        ids.iter().filter_map(|&&id| determine_kind(cx, id, multiple_packages)).collect()
    } else if cx.current_package().is_none() {
        let ids: Vec<_> = cx
            .workspace_members()
            .filter(|&&id| {
                !cx.exclude.iter().any(|e| match_pkg_spec(cx.packages(id), e).unwrap_or(false))
            })
            .collect();
        let multiple_packages = ids.len() > 1;
        ids.iter().filter_map(|&&id| determine_kind(cx, id, multiple_packages)).collect()
    } else {
        let current_package = &cx.packages(cx.current_package().unwrap()).name;
        let multiple_packages = false;
        cx.workspace_members()
            .find(|&&id| cx.packages(id).name == *current_package)
            .filter(|&&id| {
                !cx.exclude.iter().any(|e| match_pkg_spec(cx.packages(id), e).unwrap_or(false))
            })
            .and_then(|&id| determine_kind(cx, id, multiple_packages).map(|p| vec![p]))
            .unwrap_or_default()
    })
}

fn msrv_resolver_fallback(cx: &Context) -> Result<bool> {
    if let Some(value) = env::var_os("CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS") {
        return Ok(value == "fallback");
    }
    for path in cargo_config2::Walk::new(&cx.current_dir) {
        let config: toml_edit::DocumentMut = std::fs::read_to_string(path)?.parse()?;
        if let Some(value) = config
            .get("resolver")
            .and_then(|resolver| resolver.get("incompatible-rust-versions"))
        {
            return Ok(value.as_str() == Some("fallback"));
        }
        // Do not infer the effective setting through configurations with includes.
        if config.contains_key("include") {
            return Ok(false);
        }
    }
    Ok(false)
}

fn versioned_cargo_exec_on_packages(
    cx: &Context,
    packages: &[PackageRuns<'_>],
    cargo_version: u32,
    progress: &mut Progress,
    keep_going: &mut KeepGoing,
    generate_lockfile: &mut bool,
    regenerate_lockfile_on_51_or_up: &mut bool,
) -> Result<()> {
    // Do not use `cargo +<toolchain>` due to a rustup bug: https://github.com/rust-lang/rustup/issues/3036
    let mut line = cmd!("rustup");
    line.leading_arg("run");

    let toolchain = format!("1.{cargo_version}");
    let print_output = true;
    rustup::install_toolchain(&toolchain, &cx.target, print_output, cx.log_group)?;
    if *generate_lockfile || *regenerate_lockfile_on_51_or_up && cargo_version >= 51 {
        let mut line = line.clone();
        line.leading_arg(&toolchain);
        line.leading_arg("cargo");
        line.arg("generate-lockfile");
        if let Some(pid) = cx.current_package() {
            let package = cx.packages(pid);
            if !cx.no_manifest_path {
                line.arg("--manifest-path");
                line.arg(
                    package
                        .manifest_path
                        .strip_prefix(&cx.current_dir)
                        .unwrap_or(&package.manifest_path),
                );
            }
        }
        line.run_with_output()?;
        *generate_lockfile = false;
        *regenerate_lockfile_on_51_or_up = false;
    }
    if !cx.locked && cargo_version < 51 {
        *regenerate_lockfile_on_51_or_up = true;
    }

    line.leading_arg(&toolchain);
    line.leading_arg("cargo");
    if cx.clean_per_version {
        cargo_clean(cx, None, &line)?;
    }

    line.apply_context(cx);
    exec_on_packages(cx, packages, line, progress, keep_going, cargo_version)
}

fn default_cargo_exec_on_packages(
    cx: &Context,
    packages: &[PackageRuns<'_>],
    progress: &mut Progress,
    keep_going: &mut KeepGoing,
) -> Result<()> {
    let mut line = cx.cargo();
    line.apply_context(cx);
    exec_on_packages(cx, packages, line, progress, keep_going, cx.cargo_version)
}

fn exec_on_packages(
    cx: &Context,
    packages: &[PackageRuns<'_>],
    mut line: ProcessBuilder<'_>,
    progress: &mut Progress,
    keep_going: &mut KeepGoing,
    cargo_version: u32,
) -> Result<()> {
    match cx.workspace_behavior {
        WorkspaceBehavior::Default => {}
        WorkspaceBehavior::Cargo => line.append_features_from_args(cx, None),
    }
    if cx.target.is_empty() || cargo_version >= 64 {
        // TODO: We should test that cargo's multi-target build does not break the resolver behavior required for a correct check.
        for target in &cx.target {
            line.arg("--target");
            line.arg(target);
        }
        match cx.workspace_behavior {
            WorkspaceBehavior::Default => packages.iter().try_for_each(|pkg| {
                exec_on_package(cx, pkg.id, &pkg.kind, &line, progress, keep_going)
            }),
            WorkspaceBehavior::Cargo => exec_cargo(cx, None, &line, progress, keep_going),
        }
    } else {
        cx.target.iter().try_for_each(|target| {
            let mut line = line.clone();
            line.arg("--target");
            line.arg(target);
            match cx.workspace_behavior {
                WorkspaceBehavior::Default => packages.iter().try_for_each(|pkg| {
                    exec_on_package(cx, pkg.id, &pkg.kind, &line, progress, keep_going)
                }),
                WorkspaceBehavior::Cargo => exec_cargo(cx, None, &line, progress, keep_going),
            }
        })
    }
}

fn exec_on_package(
    cx: &Context,
    id: PackageId,
    kind: &Kind<'_>,
    line: &ProcessBuilder<'_>,
    progress: &mut Progress,
    keep_going: &mut KeepGoing,
) -> Result<()> {
    let package = cx.packages(id);

    let mut line = line.clone();
    line.append_features_from_args(cx, Some(id));

    if !cx.no_manifest_path {
        line.arg("--manifest-path");
        line.arg(
            package.manifest_path.strip_prefix(&cx.current_dir).unwrap_or(&package.manifest_path),
        );
    }

    match kind {
        Kind::Normal => {
            // only run with default features
            return exec_cargo(cx, Some(id), &line, progress, keep_going);
        }
        Kind::Each { .. } | Kind::Powerset { .. } => {}
    }

    // Run with --all-features first: https://github.com/taiki-e/cargo-hack/issues/246
    // https://github.com/taiki-e/cargo-hack/issues/42
    // https://github.com/rust-lang/cargo/pull/8799
    // > --all-features will now enable features for inactive optional dependencies.
    let pkg_features = cx.pkg_features(id);
    let exclude_all_features = cx.exclude_all_features
        || match kind {
            Kind::Each { .. } => {
                pkg_features.optional_deps().is_empty() && pkg_features.normal().len() <= 1
            }
            Kind::Powerset { .. } => {
                pkg_features.optional_deps().is_empty()
                    || match &cx.optional_deps {
                        // Skip when all optional deps are already included in powerset
                        Some(opt_deps) => opt_deps.is_empty() && cx.depth.is_none(),
                        None => false,
                    }
            }
            Kind::Normal => unreachable!(),
        };
    if !exclude_all_features {
        let mut line = line.clone();
        // run with all features
        // https://github.com/taiki-e/cargo-hack/issues/42
        line.arg("--all-features");
        exec_cargo(cx, Some(id), &line, progress, keep_going)?;
    }

    if !cx.no_default_features {
        line.arg("--no-default-features");
    }

    // if `metadata.packages[].features` has `default` feature, users can
    // specify `--features=default`, so it should be one of the combinations.
    // Otherwise, "run with default features" is basically the same as
    // "run with no default features".

    if !cx.exclude_no_default_features {
        // run with no default features if the package has other features
        exec_cargo(cx, Some(id), &line, progress, keep_going)?;
    }

    match kind {
        Kind::Each { features } => {
            for &f in features {
                exec_cargo_with_features(cx, id, &line, progress, keep_going, &[f])?;
            }
        }
        Kind::Powerset { features } => {
            let features =
                if exclude_all_features && features.len() > 1 && cx.depth.unwrap_or(usize::MAX) > 1
                {
                    // If --all-features case is skipped, run with the biggest feature combination early (first or second): https://github.com/taiki-e/cargo-hack/issues/246
                    // TODO: The last combination is usually the biggest feature combination, but
                    //       in some cases this is not the case due to deduplication of the powerset.
                    //       See todo comment in powerset_deduplication test for example.
                    let last = features.last().unwrap();
                    exec_cargo_with_features(cx, id, &line, progress, keep_going, last)?;
                    &features[..features.len() - 1]
                } else {
                    features
                };
            for f in features {
                exec_cargo_with_features(cx, id, &line, progress, keep_going, f)?;
            }
        }
        Kind::Normal => unreachable!(),
    }

    Ok(())
}

fn exec_cargo_with_features(
    cx: &Context,
    id: PackageId,
    line: &ProcessBuilder<'_>,
    progress: &mut Progress,
    keep_going: &mut KeepGoing,
    features: &[&Feature],
) -> Result<()> {
    let mut line = line.clone();
    line.append_features(features);
    exec_cargo(cx, Some(id), &line, progress, keep_going)
}

#[derive(Default)]
struct KeepGoing {
    count: u64,
    failed_commands: BTreeMap<String, Vec<String>>,
}

impl fmt::Display for KeepGoing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "failed to run {} commands\n", self.count)?;
        writeln!(f, "failed commands:")?;
        for (pkg, commands) in &self.failed_commands {
            writeln!(f, "    {pkg}:")?;
            for cmd in commands {
                writeln!(f, "        {cmd}")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LogGroup {
    None,
    GithubActions,
}

impl LogGroup {
    fn auto() -> Self {
        if env::var_os("GITHUB_ACTIONS").is_some() { Self::GithubActions } else { Self::None }
    }

    fn print(self, msg: &str) -> Option<LogGroupGuard> {
        match self {
            Self::GithubActions => {
                println!("::group::{msg}");
                Some(LogGroupGuard)
            }
            Self::None => {
                info!("{msg}");
                None
            }
        }
    }
}

struct LogGroupGuard;
impl Drop for LogGroupGuard {
    fn drop(&mut self) {
        println!("::endgroup::");
    }
}

impl FromStr for LogGroup {
    type Err = Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "github-actions" => Ok(Self::GithubActions),
            other => bail!(
                "argument for --log-group must be none or github-actions, but found `{other}`"
            ),
        }
    }
}

pub(crate) struct Partition {
    index: usize,
    count: usize,
}

impl FromStr for Partition {
    type Err = Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.split('/').map(str::parse::<usize>).collect::<Vec<_>>()[..] {
            [Ok(m), Ok(n)] if 0 < m && m <= n => Ok(Self { index: m - 1, count: n }),
            _ => bail!("bad or out-of-range partition: {s}"),
        }
    }
}

fn exec_cargo(
    cx: &Context,
    id: Option<PackageId>,
    line: &ProcessBuilder<'_>,
    progress: &mut Progress,
    keep_going: &mut KeepGoing,
) -> Result<()> {
    let res = exec_cargo_inner(cx, id, line, progress);
    if cx.keep_going {
        if let Err(e) = res {
            error!("{e:#}");
            keep_going.count = keep_going.count.saturating_add(1);
            let name = if let Some(id) = id { &*cx.packages(id).name } else { "" };
            if !keep_going.failed_commands.contains_key(name) {
                keep_going.failed_commands.insert(name.to_owned(), vec![]);
            }
            keep_going.failed_commands.get_mut(name).unwrap().push(format!("{line:#}"));
        }
        Ok(())
    } else {
        res
    }
}

fn exec_cargo_inner(
    cx: &Context,
    id: Option<PackageId>,
    line: &ProcessBuilder<'_>,
    progress: &mut Progress,
) -> Result<()> {
    if progress.count != 0 && !cx.print_command_list && cx.log_group == LogGroup::None {
        eprintln!();
    }

    if let Some(partition) = &cx.partition {
        if !progress.in_partition(partition) {
            let _guard = log_and_update_progress(cx, id, line, progress, "skipping");
            return Ok(());
        }
    }

    if cx.clean_per_run {
        cargo_clean(cx, id, line)?;
    }

    if cx.print_command_list {
        print_command(line.clone());
        return Ok(());
    }

    let _guard = log_and_update_progress(cx, id, line, progress, "running");

    line.run()
}

fn cargo_clean(cx: &Context, id: Option<PackageId>, cargo: &ProcessBuilder<'_>) -> Result<()> {
    // The original Cargo may belong to a toolchain that has already been uninstalled.
    let mut line = if cx.clean_toolchain_per_version { cargo.new_command() } else { cx.cargo() };
    line.arg("clean");
    if cx.locked {
        line.arg("--locked");
    }
    if let Some(id) = id {
        line.arg("--package");
        line.arg(&*cx.packages(id).name);
    }

    if cx.print_command_list {
        print_command(line);
        return Ok(());
    }

    if term::verbose() {
        // running `cargo clean [--package <package>]`
        info!("running {line}");
    }

    line.run()
}

fn print_command(mut line: ProcessBuilder<'_>) {
    let _guard = term::verbose::scoped(true);
    line.strip_program_path = true;
    let l = line.to_string();
    println!("{}", &l[1..l.len() - 1]);
}

fn log_and_update_progress(
    cx: &Context,
    id: Option<PackageId>,
    line: &ProcessBuilder<'_>,
    progress: &mut Progress,
    action: &str,
) -> Option<LogGroupGuard> {
    // running/skipping `<command>` (on <package>) (<count>/<total>)
    let mut msg = String::new();
    if term::verbose() || id.is_none() {
        write!(msg, "{action} {line}").unwrap();
    } else {
        #[allow(clippy::unnecessary_unwrap)]
        write!(msg, "{action} {line} on {}", cx.packages(id.unwrap()).name).unwrap();
    }
    progress.count += 1;
    write!(msg, " ({}/{})", progress.count, progress.total).unwrap();
    cx.log_group.print(&msg)
}
