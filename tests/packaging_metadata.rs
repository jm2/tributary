use toml::Value;

const MANIFEST: &str = include_str!("../Cargo.toml");
const ROOT_LOCK: &str = include_str!("../Cargo.lock");
const RPM_SPEC: &str = include_str!("../build-aux/rpm/tributary.spec");
const ARCH_PKGBUILD: &str = include_str!("../build-aux/arch/PKGBUILD");
const FLATPAK_MANIFEST: &str = include_str!("../build-aux/flatpak/io.github.jm2.tributary.yml");
const DESKTOP_ENTRY: &str = include_str!("../data/io.github.jm2.tributary.desktop");
const CI_WORKFLOW: &str = include_str!("../.github/workflows/ci.yml");
const RUST_TOOLCHAIN_MANIFEST: &str = include_str!("../.github/rust-toolchain.toml");
const DEPENDABOT_CONFIG: &str = include_str!("../.github/dependabot.yml");
const DEPENDABOT_AUTOMERGE: &str = include_str!("../.github/workflows/dependabot-automerge.yml");
const ANDROID_WORKFLOW: &str = include_str!("../.github/workflows/android.yml");
const RELEASE_WORKFLOW: &str = include_str!("../.github/workflows/release.yml");
const FUZZ_WORKFLOW: &str = include_str!("../.github/workflows/fuzz.yml");
const SECURITY_AUDIT_WORKFLOW: &str = include_str!("../.github/workflows/security-audit.yml");
const PACKIT_CONFIG: &str = include_str!("../.packit.yaml");
const REFINERY_CONFIG: &str = include_str!("../docs/refinery-config.md");
const COVERAGE_BASELINE: &str = include_str!("../coverage-baseline.txt");
const README: &str = include_str!("../README.md");
const BUILD_SCRIPT: &str = include_str!("../build.rs");
const BUILD_LINUX: &str = include_str!("../scripts/build-linux.sh");
const BUILD_MACOS: &str = include_str!("../scripts/build-macos.sh");
const MACOS_PACKAGE_POLICY: &str = include_str!("../scripts/macos-package-policy.sh");
const BUILD_WINDOWS: &str = include_str!("../scripts/build-windows.ps1");
const WINDOWS_AUDIO: &str = include_str!("../src/audio/windows_audio.rs");
const WINDOWS_RUNTIME_PROBE: &str = include_str!("../src/audio/runtime_probe.rs");
const MACOS_AUDIO: &str = include_str!("../src/audio/macos_audio.rs");
const MACOS_AUDIO_NATIVE: &str = include_str!("../src/audio/macos_audio_native.rs");
const MACOS_AUDIO_TESTS: &str = include_str!("../src/audio/macos_audio_tests.rs");
const PLATFORM_RUNTIME: &str = include_str!("../src/platform_runtime.rs");
/// The immutable `dtolnay/rust-toolchain` commit the release-pinned CI jobs
/// use (`@<sha> # master`). Read from the workflow, where Dependabot updates
/// it, and required to be one full commit SHA shared by every pinned use.
fn rust_toolchain_action_sha() -> &'static str {
    let prefix = "uses: dtolnay/rust-toolchain@";
    let pins: Vec<&str> = CI_WORKFLOW
        .lines()
        .filter_map(|line| line.trim().strip_prefix(prefix))
        .filter_map(|rest| rest.strip_suffix(" # master"))
        .collect();
    let sha = *pins
        .first()
        .expect("CI pins dtolnay/rust-toolchain to a commit for the declared release");
    assert!(
        sha.len() == 40
            && sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "the rust-toolchain action must be pinned to a full commit SHA, got {sha}"
    );
    assert!(
        pins.iter().all(|pin| *pin == sha),
        "every pinned rust-toolchain use must share one commit: {pins:?}"
    );
    sha
}
const FLATPAK_BUILDER_ACTION_SHA: &str = "79327416609af08178ad73b352877e51450790b3";
const FORBIDDEN_BUNDLED_COMPONENTS: &str =
    include_str!("../build-aux/packaging/forbidden-bundled-components.txt");
const BUNDLED_GSTREAMER_PLUGINS: &str =
    include_str!("../build-aux/packaging/bundled-gstreamer-plugins.txt");
const INNO_SETUP_SCRIPT: &str = include_str!("../build-aux/inno/tributary.iss");
const EQUALIZER: &str = include_str!("../src/audio/equalizer.rs");
const NOTICES_HEADER: &str = include_str!("../build-aux/packaging/THIRD-PARTY-NOTICES.header.txt");

fn manifest() -> Value {
    toml::from_str(MANIFEST).expect("Cargo.toml must parse")
}

fn locked_version(source: &str, package: &str) -> String {
    let lock: Value = toml::from_str(source).expect("Cargo lockfile must parse");
    let versions: Vec<_> = lock["package"]
        .as_array()
        .expect("Cargo lockfile must contain package records")
        .iter()
        .filter(|candidate| candidate["name"].as_str() == Some(package))
        .map(|candidate| {
            candidate["version"]
                .as_str()
                .expect("locked package must have a version")
        })
        .collect();
    assert_eq!(
        versions.len(),
        1,
        "{package} must resolve to exactly one version; actual: {versions:?}"
    );
    versions[0].to_owned()
}

fn yaml_string_list(value: &serde_yaml::Value, field: &str) -> Vec<String> {
    value
        .get(field)
        .unwrap_or_else(|| panic!("missing YAML field {field}"))
        .as_sequence()
        .unwrap_or_else(|| panic!("YAML field {field} must be a sequence"))
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_else(|| panic!("{field} entries must be strings"))
                .to_owned()
        })
        .collect()
}

fn dependabot_update<'a>(
    config: &'a serde_yaml::Value,
    ecosystem: &str,
    directory: &str,
) -> &'a serde_yaml::Value {
    let matches: Vec<_> = config["updates"]
        .as_sequence()
        .expect("Dependabot updates must be a sequence")
        .iter()
        .filter(|update| {
            update["package-ecosystem"].as_str() == Some(ecosystem)
                && update["directory"].as_str() == Some(directory)
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "Dependabot must define exactly one {ecosystem} update at {directory}"
    );
    matches[0]
}

fn parse_api_feature(feature: &str) -> Option<(u32, u32)> {
    let (major, minor) = feature.strip_prefix('v')?.split_once('_')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn dependency_api_floor(manifest: &Value, dependency: &str, minimum: (u32, u32)) -> String {
    let features = manifest["dependencies"][dependency]["features"]
        .as_array()
        .unwrap_or_else(|| panic!("{dependency} features must be an array"));
    let enabled = features
        .iter()
        .filter_map(Value::as_str)
        .filter_map(parse_api_feature)
        .max()
        .unwrap_or_else(|| panic!("{dependency} must enable a versioned API feature"));

    assert!(
        enabled >= minimum,
        "{dependency} API floor {enabled:?} is below required {minimum:?}"
    );
    format!("{}.{}", enabled.0, enabled.1)
}

fn constraint_package(entry: &str) -> &str {
    entry
        .split(|character: char| {
            character.is_ascii_whitespace()
                || character == '<'
                || character == '>'
                || character == '='
        })
        .next()
        .expect("a nonempty constraint must have a package name")
}

fn assert_exact_constraint(entries: &[&str], package: &str, expected: &str, field: &str) {
    let matching: Vec<_> = entries
        .iter()
        .copied()
        .filter(|entry| constraint_package(entry) == package)
        .collect();
    assert_eq!(
        matching,
        [expected],
        "{field} must declare exactly one synchronized constraint for {package}; actual: {entries:?}"
    );
}

fn shell_array<'a>(source: &'a str, name: &str) -> Vec<&'a str> {
    let marker = format!("{name}=(");
    let mut lines = source.lines();
    lines
        .find(|line| line.trim() == marker)
        .unwrap_or_else(|| panic!("{name} shell array must exist"));

    lines
        .take_while(|line| line.trim() != ")")
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.trim_matches(|character| character == '\'' || character == '"'))
        .collect()
}

fn desktop_value(key: &str) -> &str {
    DESKTOP_ENTRY
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(candidate, value)| (candidate == key).then_some(value))
        .unwrap_or_else(|| panic!("desktop key {key} must exist"))
}

fn workflow_job<'a>(source: &'a str, name: &str) -> &'a str {
    let marker = format!("  {name}:");
    let mut body_start = None;
    let mut offset = 0;

    for line in source.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if let Some(start) = body_start {
            if content.starts_with("  ") && !content.starts_with("    ") && content.ends_with(':') {
                return &source[start..offset];
            }
        } else if content == marker {
            body_start = Some(offset + line.len());
        }
        offset += line.len();
    }

    let start = body_start.unwrap_or_else(|| panic!("workflow job {name} must exist"));
    &source[start..]
}

fn assert_flatpak_artifact_boundary(
    source: &str,
    job_name: &str,
    label: &str,
    artifact_name: &str,
    artifact_path: &str,
) {
    let job = workflow_job(source, job_name);
    let build = job
        .find("name: Build Flatpak bundle")
        .unwrap_or_else(|| panic!("{label} must name its Flatpak build boundary"));
    let validation = job
        .find("name: Validate completed Flatpak bundle payload")
        .unwrap_or_else(|| panic!("{label} must validate the completed Flatpak"));
    let upload = job
        .find("name: Upload Flatpak")
        .unwrap_or_else(|| panic!("{label} must retain one explicit Flatpak upload"));

    assert!(
        build < validation && validation < upload,
        "{label} must validate the completed Flatpak before making it a workflow artifact"
    );
    assert!(
        job[build..validation].contains("upload-artifact: false"),
        "{label} must disable flatpak-builder's implicit pre-validation artifact upload"
    );
    assert_flatpak_builder_pin(source, job_name, label);
    assert_eq!(
        job.matches("uses: actions/upload-artifact@").count(),
        1,
        "{label} must upload the Flatpak exactly once"
    );
    let upload_step = &job[upload..];
    assert!(
        upload_step.contains(&format!("name: {artifact_name}"))
            && upload_step.contains(&format!("path: {artifact_path}"))
            && upload_step.contains("if-no-files-found: error"),
        "{label} must upload the exact validated Flatpak and fail when it is missing"
    );
}

fn assert_flatpak_builder_pin(source: &str, job_name: &str, label: &str) {
    let workflow: serde_yaml::Value = serde_yaml::from_str(source).expect("workflow YAML");
    let steps = workflow["jobs"][job_name]["steps"]
        .as_sequence()
        .expect("Flatpak job steps");
    let builds: Vec<_> = steps
        .iter()
        .filter(|step| step["name"].as_str() == Some("Build Flatpak bundle"))
        .collect();
    assert_eq!(builds.len(), 1, "{label} must have one named build step");
    let expected =
        format!("flatpak/flatpak-github-actions/flatpak-builder@{FLATPAK_BUILDER_ACTION_SHA}");
    assert_eq!(
        builds[0]["uses"].as_str(),
        Some(expected.as_str()),
        "{label} must pin the build step to the exact reviewed revision"
    );
    assert_eq!(
        steps
            .iter()
            .filter_map(|step| step["uses"].as_str())
            .filter(|uses| uses.starts_with("flatpak/flatpak-github-actions/flatpak-builder@"))
            .count(),
        1,
        "{label} must contain exactly one Flatpak builder action"
    );
}

#[test]
fn flatpak_builder_pin_rejects_inexact_revision() {
    for revision in [
        FLATPAK_BUILDER_ACTION_SHA[..10].to_owned(),
        format!("{FLATPAK_BUILDER_ACTION_SHA}-unreviewed"),
    ] {
        let changed = CI_WORKFLOW.replace(FLATPAK_BUILDER_ACTION_SHA, &revision);
        assert!(
            std::panic::catch_unwind(|| {
                assert_flatpak_builder_pin(&changed, "build-flatpak", "CI");
            })
            .is_err(),
            "an inexact revision must not satisfy the build-step pin"
        );
    }
}

#[test]
fn flatpak_builder_pin_rejects_pin_on_another_step() {
    let changed = CI_WORKFLOW.replace(
        "      - name: Build Flatpak bundle",
        "      - name: Build Flatpak bundle\n        run: echo unreviewed\n      - name: Other step",
    );
    assert!(
        std::panic::catch_unwind(|| {
            assert_flatpak_builder_pin(&changed, "build-flatpak", "CI");
        })
        .is_err(),
        "a pinned action on another step must not satisfy the build-step pin"
    );
}

#[test]
fn flatpak_artifacts_publish_once_after_compliance_validation() {
    assert_flatpak_artifact_boundary(
        CI_WORKFLOW,
        "build-flatpak",
        "CI",
        "tributary-flatpak",
        "tributary.flatpak",
    );
    assert_flatpak_artifact_boundary(
        RELEASE_WORKFLOW,
        "flatpak",
        "release",
        "tributary-linux-${{ matrix.arch }}-flatpak",
        "tributary-linux-${{ matrix.arch }}.flatpak",
    );
}

#[test]
fn release_checksums_require_one_exact_asset_set() {
    let checksums = workflow_job(RELEASE_WORKFLOW, "checksums");
    assert_release_asset_set(checksums);
    assert_release_checksum_guards(checksums);
    assert_release_checksum_guard_order(checksums);
}

fn assert_release_asset_set(checksums: &str) {
    let expected_assets = shell_array(checksums, "expected_assets");
    assert_eq!(
        expected_assets,
        [
            "tributary-aarch64.rpm",
            "tributary-amd64.deb",
            "tributary-android.apk",
            "tributary-arm64.deb",
            "tributary-linux-aarch64.flatpak",
            "tributary-linux-x86_64.flatpak",
            "tributary-macos-aarch64.dmg",
            "tributary-windows-aarch64-setup.exe",
            "tributary-windows-aarch64.zip",
            "tributary-windows-x86_64-setup.exe",
            "tributary-windows-x86_64.zip",
            "tributary-x86_64.pkg.tar.zst",
            "tributary-x86_64.rpm",
        ],
        "release checksums must cover exactly the published package set"
    );
}

fn assert_release_checksum_guards(checksums: &str) {
    for fragment in [
        "release_file_list=\"$(mktemp)\"",
        "trap 'rm -f \"$release_file_list\"' EXIT",
        ") -print0 > \"$release_file_list\"",
        "mapfile -d '' release_files < \"$release_file_list\"",
        "declare -A release_paths=()",
        "release_paths[\"$name\"]=\"$path\"",
        "${#release_paths[@]} != ${#expected_assets[@]}",
        "${release_paths[$name]+present}",
    ] {
        assert!(
            checksums.contains(fragment),
            "release checksum validation is missing its fail-closed contract: {fragment}"
        );
    }
}

fn assert_release_checksum_guard_order(checksums: &str) {
    let discovery = checksums
        .find("release_file_list=\"$(mktemp)\"")
        .expect("release artifact discovery must use a checked temporary list");
    let list_read = checksums
        .find("mapfile -d '' release_files < \"$release_file_list\"")
        .expect("the checked artifact list must be read without process substitution");
    let duplicate_guard = checksums
        .find("Duplicate release artifact filename")
        .expect("duplicate package basenames must be rejected");
    let exact_count_guard = checksums
        .find("unique release assets; found")
        .expect("the unique package count must be exact");
    let missing_guard = checksums
        .find("Missing release artifact")
        .expect("every expected package basename must be present");
    let hashing = checksums
        .find("digest=\"$(sha256sum")
        .expect("validated release packages must be hashed");
    assert!(
        discovery < list_read
            && list_read < duplicate_guard
            && duplicate_guard < exact_count_guard
            && exact_count_guard < missing_guard
            && missing_guard < hashing,
        "checked discovery plus duplicate, extra, and missing guards must run before hashing"
    );
    assert!(
        !checksums.contains("sort -u") && !checksums.contains("< <("),
        "release checksums must neither hide duplicate names nor lose discovery failures"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn release_checksum_hash_failure_is_terminal() {
    let script = checksum_step_script(RELEASE_WORKFLOW);
    let assets = shell_array(&script, "expected_assets").join("\n");
    assert_checksum_hash_failure_is_terminal(&script, &assets, 23);
}

#[cfg(target_os = "linux")]
#[test]
fn ci_checksum_hash_failure_is_terminal() {
    assert_checksum_hash_failure_is_terminal(
        &checksum_step_script(CI_WORKFLOW),
        "tributary.zip",
        1,
    );
}

#[cfg(target_os = "linux")]
fn checksum_step_script(source: &str) -> String {
    let workflow: serde_yaml::Value = serde_yaml::from_str(source).unwrap();
    let steps = workflow["jobs"]["checksums"]["steps"]
        .as_sequence()
        .unwrap();
    steps
        .iter()
        .find(|step| step["name"].as_str() == Some("Generate SHA256SUMS"))
        .unwrap()["run"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[cfg(target_os = "linux")]
fn assert_checksum_hash_failure_is_terminal(script: &str, assets: &str, exit_code: i32) {
    let output = std::process::Command::new("bash")
        .args([
            "-e",
            "-c",
            r#"
test_dir="$(mktemp -d "${TMPDIR:-/var/tmp}/tributary-checksums.XXXXXX")"
trap 'rm -rf "$test_dir"' EXIT
cd "$test_dir"
mkdir artifacts bin
while IFS= read -r asset; do : > "artifacts/$asset"; done <<< "$EXPECTED_ASSETS"
printf '#!/bin/sh\necho "injected checksum failure" >&2\nexit 23\n' > bin/sha256sum
chmod +x bin/sha256sum
export PATH="$test_dir/bin:$PATH"
bash -e -c "$1"
"#,
            "checksum-test",
            script,
        ])
        .env("EXPECTED_ASSETS", assets)
        .output()
        .expect("run the checksum script with an injected hashing failure");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("injected checksum failure"),
        "hashing must run: {stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(exit_code),
        "hashing failure must prevent publication: {stderr}"
    );
}

fn forbidden_bundle_tokens() -> Vec<&'static str> {
    FORBIDDEN_BUNDLED_COMPONENTS
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

fn bundle_policy_matches(filename: &str, tokens: &[&str]) -> bool {
    let filename = filename.to_ascii_lowercase();
    tokens
        .iter()
        .any(|token| filename.contains(&token.to_ascii_lowercase()))
}

fn bundle_policy_matches_relative_path(path: &str, tokens: &[&str]) -> bool {
    path.split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .any(|component| bundle_policy_matches(component, tokens))
}

#[test]
fn windows_build_scopes_compiler_tools_to_the_rust_target() {
    let compact_build_windows: String = BUILD_WINDOWS
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .map(|character| character.to_ascii_lowercase())
        .collect();
    assert!(
        BUILD_WINDOWS
            .contains(r#"$ToolEnvTarget = $RustTarget.Replace("-", "_").Replace(".", "_")"#),
        "Windows tool variables must use Cargo's target-qualified spelling"
    );

    for (tool, clang_binary, gcc_binary) in [
        ("DLLTOOL", "llvm-dlltool.exe", "dlltool.exe"),
        ("CC", "clang.exe", "gcc.exe"),
        ("CXX", "clang++.exe", "g++.exe"),
        ("AR", "llvm-ar.exe", "ar.exe"),
    ] {
        for binary in [clang_binary, gcc_binary] {
            let assignment = format!(
                r#"[Environment]::SetEnvironmentVariable("{tool}_$ToolEnvTarget", (Join-Path $MsysPath "bin\{binary}"), "Process")"#
            );
            assert!(
                BUILD_WINDOWS.contains(&assignment),
                "Windows build is missing target-qualified {tool} mapping to {binary}"
            );
        }
        let tool = tool.to_ascii_lowercase();
        assert!(
            !compact_build_windows.contains(&format!("$env:{tool}="))
                && !compact_build_windows.contains(&format!(r#"setenvironmentvariable("{tool}","#))
                && !compact_build_windows.contains(&format!("setenvironmentvariable('{tool}',")),
            "generic {tool} assignment must not contaminate MSVC host build dependencies"
        );
    }
}

#[test]
fn bundled_component_policy_blocks_disc_decryption_without_hiding_codecs() {
    let tokens = forbidden_bundle_tokens();
    assert!(
        !tokens.is_empty(),
        "the shared bundle policy must not be empty"
    );

    let mut unique = std::collections::HashSet::new();
    for token in &tokens {
        assert_eq!(
            *token,
            token.to_ascii_lowercase(),
            "policy tokens must use a canonical lowercase spelling"
        );
        assert!(
            token
                .chars()
                .all(|character| character.is_ascii_alphanumeric()
                    || matches!(character, '.' | '_' | '+' | '-')),
            "policy token contains a character rejected by the packaging scripts: {token}"
        );
        assert!(unique.insert(*token), "duplicate policy token: {token}");
    }

    for required in [
        "dvdcss",
        "dvd-pkg",
        "dvdread",
        "dvdnav",
        "aacs",
        "bdplus",
        "gstbluray",
        "mmbd",
        "makemkv",
        "decss",
        "dvdcpxm",
        "resindvd",
        "dvdspu",
        "widevinecdm",
        "playready",
        "fairplay",
        "keydb.cfg",
        "fdk-aac",
        "fdkaac",
    ] {
        assert!(tokens.contains(&required), "policy is missing {required}");
    }

    for forbidden in [
        "libdvdcss-2.dll",
        "LIBDVDCSS-2.DLL",
        "libdvdread-8.dll",
        "libdvdnav-4.dll",
        "libaacs-0.dll",
        "aacs.dll",
        "vendor-AaCs-runtime-helper.dll",
        "libbdplus-0.dll",
        "bdplus.dll",
        "prefix-libbdplus-0-suffix.dll",
        "libgstbluray.dll",
        "libmmbd64.dll",
        "MakeMKVcon.exe",
        "libdecss.dll",
        "libdvdcpxm.dll",
        "libgstresindvd.dll",
        "libgstdvdspu.dll",
        "widevinecdm.dll",
        "playready.dll",
        "FairPlayRuntime.dll",
        "KEYDB.CFG",
        "libfdk-aac-2.dll",
        "libgstfdkaac.dll",
    ] {
        assert!(
            bundle_policy_matches(forbidden, &tokens),
            "forbidden component escaped the filename policy: {forbidden}"
        );
    }

    for ordinary_runtime in [
        "libgstlibav.dll",
        "libgstfaad.dll",
        "libgstaudioparsers.dll",
        "libgstaes.dll",
        "libgstdvdlpcmdec.dll",
        "libgstdvdsub.dll",
        "libbluray-3.dll",
        "libsoup-3.0-0.dll",
        "libssl-3-x64.dll",
        "libcrypto-3-x64.dll",
    ] {
        assert!(
            !bundle_policy_matches(ordinary_runtime, &tokens),
            "ordinary codec/runtime is overmatched by the policy: {ordinary_runtime}"
        );
    }
    assert!(
        bundle_policy_matches_relative_path(r"plugins\WidevineCDM\helper.dll", &tokens),
        "an innocuous leaf beneath a forbidden directory must still be rejected"
    );
    assert!(
        !bundle_policy_matches_relative_path(r"plugins\audio\helper.dll", &tokens),
        "ordinary relative path components must remain eligible"
    );
}

/// Allowlist entries as (plugin, platform); `None` ships on every platform.
fn bundled_gstreamer_plugins() -> Vec<(&'static str, Option<&'static str>)> {
    BUNDLED_GSTREAMER_PLUGINS
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next().expect("allowlist entry has a plugin name");
            let platform = fields.next();
            assert!(
                fields.next().is_none(),
                "allowlist entry has extra fields: {line}"
            );
            (name, platform)
        })
        .collect()
}

#[test]
fn release_plugin_allowlist_is_well_formed_and_ships_what_the_code_creates() {
    let plugins = bundled_gstreamer_plugins();
    let tokens = forbidden_bundle_tokens();
    let mut unique = std::collections::HashSet::new();
    for (name, platform) in &plugins {
        assert!(
            name.chars().all(|character| character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'),
            "allowlist entry uses a spelling the bundlers reject: {name}"
        );
        assert!(
            matches!(platform, None | Some("windows" | "macos")),
            "allowlist entry names an unknown platform: {name}"
        );
        assert!(unique.insert(*name), "duplicate allowlist entry: {name}");
        assert!(
            !bundle_policy_matches(&format!("libgst{name}.dll"), &tokens),
            "allowlist names a forbidden component: {name}"
        );
    }
    let ships = |plugin: &str, target: &str| {
        plugins
            .iter()
            .any(|(name, platform)| *name == plugin && platform.is_none_or(|only| only == target))
    };

    // Every element the application or its packaged probes create, the code
    // that creates it, and the plugin that must ship it.
    for (element, source, plugin, targets) in [
        (
            "playbin3",
            WINDOWS_RUNTIME_PROBE,
            "playback",
            &["windows", "macos"][..],
        ),
        (
            "souphttpsrc",
            WINDOWS_RUNTIME_PROBE,
            "soup",
            &["windows", "macos"],
        ),
        (
            "fakesink",
            WINDOWS_RUNTIME_PROBE,
            "coreelements",
            &["windows", "macos"],
        ),
        (
            "filesrc",
            WINDOWS_RUNTIME_PROBE,
            "coreelements",
            &["windows", "macos"],
        ),
        (
            "wasapi2sink",
            WINDOWS_RUNTIME_PROBE,
            "wasapi2",
            &["windows"],
        ),
        ("identity", PLATFORM_RUNTIME, "coreelements", &["macos"]),
        ("capsfilter", PLATFORM_RUNTIME, "coreelements", &["macos"]),
        ("osxaudiosink", PLATFORM_RUNTIME, "osxaudio", &["macos"]),
        (
            "audioconvert",
            EQUALIZER,
            "audioconvert",
            &["windows", "macos"],
        ),
        (
            "audioresample",
            EQUALIZER,
            "audioresample",
            &["windows", "macos"],
        ),
        ("volume", EQUALIZER, "volume", &["windows", "macos"]),
        (
            "equalizer-nbands",
            EQUALIZER,
            "equalizer",
            &["windows", "macos"],
        ),
        ("rglimiter", EQUALIZER, "replaygain", &["windows", "macos"]),
    ] {
        assert!(
            source.contains(element),
            "{element} is no longer created by its source"
        );
        for target in targets {
            assert!(
                ships(plugin, target),
                "{target} bundle lacks {plugin} for {element}"
            );
        }
    }
}

#[test]
fn release_plugin_allowlist_covers_supported_formats_and_excludes_unused_media() {
    let plugins = bundled_gstreamer_plugins();
    let ships = |plugin: &str, target: &str| {
        plugins
            .iter()
            .any(|(name, platform)| *name == plugin && platform.is_none_or(|only| only == target))
    };
    // Typefinding, parsers, demuxers, and decoders for MP3, FLAC, AAC/ALAC
    // (M4A), Ogg Vorbis/Opus, WAV, AIFF, and WMA (ASF + libav).
    for plugin in [
        "typefindfunctions",
        "audioparsers",
        "id3demux",
        "mpg123",
        "flac",
        "isomp4",
        "libav",
        "ogg",
        "vorbis",
        "opus",
        "wavparse",
        "aiff",
        "asf",
    ] {
        for target in ["windows", "macos"] {
            assert!(
                ships(plugin, target),
                "{target} bundle lacks format plugin {plugin}"
            );
        }
    }
    assert!(!ships("wasapi2", "macos") && !ships("osxaudio", "windows"));

    for unused in [
        "fdkaac", "faac", "x264", "x265", "openh264", "aom", "svtav1", "vpx", "webrtc", "rtmp",
        "rtmp2", "srt", "vulkan", "nvcodec", "d3d11", "d3d12", "qsv", "va", "opengl",
    ] {
        assert!(
            !plugins.iter().any(|(name, _)| *name == unused),
            "unused encoder, video, or network plugin is allowlisted: {unused}"
        );
    }
}

#[test]
fn windows_bundle_ships_only_allowlisted_plugins_gdbus_and_notices() {
    let build_windows = BUILD_WINDOWS.replace("\r\n", "\n");
    let position = |fragment: &str| {
        build_windows
            .find(fragment)
            .unwrap_or_else(|| panic!("Windows bundler lost: {fragment}"))
    };
    assert!(
        build_windows.contains("build-aux\\packaging\\bundled-gstreamer-plugins.txt")
            && build_windows.contains(
                "Import-BundledGStreamerPluginAllowlist $BundledGStreamerPluginAllowlistPath 'windows'"
            )
            && build_windows.contains("foreach ($pluginName in $BundledGStreamerPluginNames)")
            && !build_windows.contains("Sync-Directory $gstPluginSrc"),
        "the Windows bundle must copy only allowlisted GStreamer plugins"
    );
    assert!(
        build_windows.contains("if ($sourceMember.Extension -ieq '.a') { continue }")
            && build_windows.contains("$_.Extension -ieq '.a'"),
        "static and import libraries must be neither copied nor shipped"
    );

    let stale_purge =
        position("$staleReleaseMembers = @(Get-UnlistedWindowsGStreamerPluginMembers $DIST)");
    let executable_copy = position("Copy-WindowsBundleFileForced $exePath $exeBundleDest");
    let gdbus_copy = position("Copy-WindowsBundleFileForced $gdbusSrc $gdbusDest");
    let closure_seed =
        position("$initialDllScanTargets = @(Get-WindowsTreeMembersWithoutReparseTraversal $DIST");
    let notices = position("Write-WindowsThirdPartyNotices -Root $DIST");
    let probe = position("# ── Packaged Runtime Probe");
    let archive_section = position("# ── Zip Archive");
    let archive = position("Write-Info \"Creating zip archive...\"");
    let final_contents = build_windows[archive_section..]
        .find("Assert-WindowsBundleReleaseContents $DIST")
        .map(|offset| archive_section + offset)
        .expect("the final tree must pass the release-contents contract");
    assert!(
        stale_purge < executable_copy
            && gdbus_copy < closure_seed
            && closure_seed < notices
            && notices < probe
            && final_contents < archive,
        "purge stale members first, resolve gdbus imports, and attribute the finished tree before the probe and ZIP"
    );
    assert!(
        build_windows.contains("$gdbusSrc = Join-Path $MsysPath \"bin\\gdbus.exe\"")
            && build_windows.contains("$gdbusDest = Join-Path $DIST \"gdbus.exe\"")
            && build_windows.contains("'gdbus.exe',")
            && build_windows.contains("'libgio-2.0-0.dll',"),
        "gdbus.exe must be bundled beside libgio and asserted there"
    );

    let installer_only = position("# ── Inno Setup only mode");
    let installer_compile = build_windows[installer_only..]
        .find("& $iscc")
        .map(|offset| installer_only + offset)
        .expect("the installer-only path must invoke Inno Setup");
    assert!(
        build_windows[installer_only..installer_compile]
            .contains("Assert-WindowsBundleReleaseContents $sourceDir")
            && build_windows
                .matches("Assert-WindowsBundleReleaseContents $sourceDir")
                .count()
                == 2,
        "both installer paths must recheck the release contents of their source tree"
    );
    assert!(
        INNO_SETUP_SCRIPT.contains("[InstallDelete]")
            && INNO_SETUP_SCRIPT
                .contains("Type: filesandordirs; Name: \"{app}\\lib\\gstreamer-1.0\"")
            && INNO_SETUP_SCRIPT.contains("Type: files; Name: \"{app}\\*.dll\"")
            && INNO_SETUP_SCRIPT.contains("CloseApplicationsFilter=tributary.exe,gdbus.exe"),
        "upgrades must drop plugins and DLLs a previous release installed"
    );
}

#[test]
fn macos_bundle_ships_only_allowlisted_plugins_and_notices() {
    let position = |fragment: &str| {
        BUILD_MACOS
            .find(fragment)
            .unwrap_or_else(|| panic!("macOS bundler lost: {fragment}"))
    };
    assert!(
        BUILD_MACOS.contains("build-aux/packaging/bundled-gstreamer-plugins.txt")
            && BUILD_MACOS.contains(
                "macos_gstreamer_allowlist_load \"$MACOS_GSTREAMER_PLUGIN_ALLOWLIST\" macos"
            )
            && BUILD_MACOS
                .contains("for plugin_name in \"${MACOS_GSTREAMER_PLUGIN_NAMES[@]}\"; do")
            && !BUILD_MACOS.contains("for plugin in \"${GST_PLUGIN_SRC}\"/*.dylib"),
        "the macOS bundle must copy only allowlisted GStreamer plugins"
    );
    assert!(
        BUILD_MACOS.contains("MACOS_BUNDLED_BINARY_SOURCES+=(\"$src\")")
            && BUILD_MACOS.contains("MACOS_BUNDLED_BINARY_SOURCES+=(\"$plugin\")"),
        "every copied Homebrew binary must be attributed in the notices"
    );
    let notices =
        position("macos_write_third_party_notices \"$RESOURCES_DIR\" \"$HOMEBREW_CELLAR\"");
    let contents = position("if ! macos_validate_release_contents \"$APP_BUNDLE\"; then");
    let sign = position("codesign --force --deep --sign - \"$APP_BUNDLE\"");
    let dmg = position("  create-dmg \\");
    let dmg_contents = BUILD_MACOS
        .rfind("if ! macos_validate_release_contents \"$APP_BUNDLE\"; then")
        .expect("the DMG path must recheck release contents");
    assert!(
        notices < contents && contents < sign && sign < dmg_contents && dmg_contents < dmg,
        "notices and the plugin allowlist must be validated before signing and before the DMG"
    );
    assert!(
        MACOS_PACKAGE_POLICY.contains("Source code offer")
            && MACOS_PACKAGE_POLICY.contains("-iname 'COPYING*'"),
        "the macOS release contract must require the source offer and copy keg licenses"
    );
    assert!(
        NOTICES_HEADER.contains("Source code offer")
            && NOTICES_HEADER.contains("For at least three years")
            && NOTICES_HEADER.contains("@PACKAGER@")
            && NOTICES_HEADER.contains("@RECIPES@"),
        "the shared notices header must carry the GPL source offer"
    );
}

#[test]
fn windows_bundle_loads_policy_and_rejects_reparse_points() {
    let build_windows = BUILD_WINDOWS.replace("\r\n", "\n");
    assert!(
        build_windows.contains("build-aux\\packaging\\forbidden-bundled-components.txt")
            && build_windows.contains("Required bundled-component policy is missing")
            && build_windows.contains("Bundled-component policy contains no filename tokens")
            && build_windows
                .contains("Bundled-component policy contains an invalid filename token")
            && build_windows
                .contains("Bundled-component policy contains a duplicate filename token")
            && build_windows.contains("[System.StringComparison]::OrdinalIgnoreCase"),
        "Windows packaging must load the shared policy fail-closed and match it case-insensitively"
    );
    assert!(
        build_windows.contains("-SkipForbiddenComponents")
            && build_windows.contains("Test-ForbiddenBundledRelativePath $relPath")
            && build_windows.contains("Remove-ForbiddenWindowsBundleMembers $DstDir")
            && build_windows.contains("Remove-ForbiddenWindowsBundleMembers $DIST"),
        "the plugin sync must reject forbidden relative components and purge stale destinations"
    );
    assert!(
        build_windows.contains("Get-WindowsTreeMembersWithoutReparseTraversal")
            && build_windows.contains("Get-ChildItem -LiteralPath $directory -Force -ErrorAction Stop")
            && build_windows.contains("[System.IO.FileAttributes]::ReparsePoint")
            && build_windows.contains("Sort-Object")
            && build_windows.contains("$_.FullName.Length")
            && build_windows.contains("$member.Delete()"),
        "stale/final scans must include directories and hidden members, avoid reparse traversal, and delete deepest-first without recursion"
    );
    assert!(
        build_windows.contains("Get-WindowsBundleReparsePointMembers")
            && build_windows.contains("$reparsePointMembers")
            && build_windows.contains("$rootIsReparsePoint")
            && build_windows.contains("filesystem reparse point(s)")
            && build_windows.contains(
                "Refusing to sync filesystem reparse point into the Windows bundle"
            )
            && build_windows.contains(
                "Refusing to sync into a Windows destination tree containing a filesystem reparse point"
            )
            && build_windows.contains(
                "Refusing to copy filesystem reparse point into the Windows bundle"
            ),
        "final artifacts and every copy path must reject reparse points"
    );
    assert!(
        build_windows.contains(
            "$initialDllScanTargets = @(Get-WindowsTreeMembersWithoutReparseTraversal $DIST"
        ) && build_windows.contains("$_.Extension -ieq '.dll' -or $_.Extension -ieq '.drv'")
            && !build_windows.contains("Get-ChildItem -Path \"$DIST\\lib\" -Recurse -Filter *.dll"),
        "PE import scanning must seed every hidden-inclusive DLL/DRV/EXE in the complete bundle"
    );
    let root_reparse_assertion = build_windows
        .find("Assert-WindowsBundleRootIsNotReparsePoint $DIST")
        .expect("the bundle root must receive an early reparse check");
    let lib_directory_creation = build_windows
        .find("New-Item -ItemType Directory -Force \"$DIST\\lib\"")
        .expect("the first bundle child-directory write must remain recognizable");
    assert!(
        root_reparse_assertion < lib_directory_creation,
        "the bundle root must be rejected before creating its first child"
    );
    let first_dist_assertion = build_windows
        .find("Assert-WindowsBundleComponentPolicy $DIST")
        .expect("the incremental dist tree must be validated");
    let executable_copy = build_windows
        .find("Copy-WindowsBundleFileForced $exePath $exeBundleDest")
        .expect("the executable copy boundary must remain recognizable");
    assert!(
        first_dist_assertion < executable_copy,
        "an existing destination reparse point must fail before any bundle write"
    );
    let validated_source = build_windows
        .find("function Get-ValidatedWindowsBundleCopySourceItem")
        .expect("all Windows bundle copies must share a validated source boundary");
    let forced_copy = build_windows
        .find("function Copy-WindowsBundleFileForced")
        .expect("unconditional Windows bundle copies must use a guarded helper");
    let scanner_copy = build_windows
        .find("Copy-WindowsBundleFileForced $gstScannerSrc $gstScannerDest")
        .expect("the GStreamer scanner copy must use the guarded helper");
    assert!(validated_source < forced_copy && forced_copy < executable_copy);
    assert!(forced_copy < scanner_copy);
    assert!(
        build_windows
            .contains("Refusing to overwrite filesystem reparse point in the Windows bundle")
            && !build_windows.contains("Copy-Item $exePath $DIST -Force")
            && !build_windows.contains(
                "Copy-Item -LiteralPath $gstScannerSrc -Destination $gstScannerDest -Force"
            ),
        "the executable and scanner must not bypass source/destination reparse validation"
    );
}

#[test]
fn windows_bundle_applies_policy_at_copy_and_installer_boundaries() {
    let build_windows = BUILD_WINDOWS.replace("\r\n", "\n");
    let closure_rejection = build_windows
        .find("if (Test-ForbiddenBundledComponentName $dllName)")
        .expect("the recursive PE closure must reject a forbidden import");
    let closure_copy = build_windows[closure_rejection..]
        .find("$srcPath = Join-Path $ArchitectureBin $dllName")
        .map(|offset| closure_rejection + offset)
        .expect("the PE closure copy boundary must remain recognizable");
    assert!(
        closure_rejection < closure_copy,
        "the closure must reject a forbidden DLL before resolving or copying it"
    );

    let installer_only = build_windows
        .find("# ── Inno Setup only mode")
        .expect("the installer-only path must exist");
    let installer_assertion = build_windows[installer_only..]
        .find("Assert-WindowsBundleComponentPolicy $sourceDir")
        .map(|offset| installer_only + offset)
        .expect("the installer-only path must validate its existing dist tree");
    let installer_compile = build_windows[installer_assertion..]
        .find("& $iscc")
        .map(|offset| installer_assertion + offset)
        .expect("the Inno compiler invocation must remain recognizable");
    let installer_pe_assertion = build_windows[installer_assertion..]
        .find("Assert-WindowsBundlePeImportPolicy $sourceDir $installerPeImportInspector")
        .map(|offset| installer_assertion + offset)
        .expect("installer-only mode must recheck every PE import in its stale source tree");
    assert!(installer_assertion < installer_pe_assertion);
    assert!(installer_pe_assertion < installer_compile);
    assert_eq!(
        build_windows
            .matches("Assert-WindowsBundleComponentPolicy $sourceDir")
            .count(),
        2,
        "both installer-only and normal Inno paths must validate their source tree"
    );

    let runtime_probe = build_windows
        .find("# ── Packaged Runtime Probe")
        .expect("the packaged runtime probe must exist");
    assert!(
        build_windows[..runtime_probe].ends_with("Assert-WindowsBundleComponentPolicy $DIST\n\n"),
        "the dist tree must pass policy immediately before the packaged executable is run"
    );
    assert!(
        build_windows.contains("if ([string]$line -notmatch '^\\s*Name\\s*:') { continue }")
            && build_windows.contains(
                "PE import inspector returned an unsupported dependency spelling for $SourceLabel"
            ),
        "the recursive closure must fail closed on an import spelling it cannot safely resolve"
    );
}

#[test]
fn windows_bundle_requires_dynamic_system_audio_output_support() {
    let installer_only = BUILD_WINDOWS
        .find("# ── Inno Setup only mode")
        .expect("the installer-only path must exist");
    let installer_compile = BUILD_WINDOWS[installer_only..]
        .find("& $iscc")
        .map(|offset| installer_only + offset)
        .expect("the installer-only path must invoke Inno Setup");
    let probe_success_gate = BUILD_WINDOWS
        .find("if ($probeFailure) { Write-Err \"Packaged Windows runtime probe failed")
        .expect("the normal packaged probe must have a failure gate");
    let receipt_write = BUILD_WINDOWS
        .find("Write-WindowsWasapi2ProbeReceipt $distFull")
        .expect("the successful normal probe must persist a capability receipt");
    let zip_boundary = BUILD_WINDOWS
        .find("# ── Zip Archive")
        .expect("the Windows ZIP boundary must exist");
    assert_eq!(
        dependency_api_floor(&manifest(), "gstreamer", (1, 16)),
        "1.16",
        "DeviceChanged handling requires the GStreamer 1.16 Rust API"
    );
    assert!(
        BUILD_WINDOWS.contains("$requiredWasapiPluginName = \"libgstwasapi2.dll\"")
            && BUILD_WINDOWS.contains("Assert-WindowsWasapi2BundleContract $DIST")
            && BUILD_WINDOWS.contains("Required wasapi2sink plugin was not PE-inspected"),
        "the Windows bundle must require and inspect its WASAPI2 output plugin"
    );
    assert!(
        BUILD_WINDOWS
            .contains("$plugin = Join-Path $Root \"lib\\gstreamer-1.0\\libgstwasapi2.dll\"")
            && BUILD_WINDOWS.contains("return \"$Root.wasapi2-probe-v2\"")
            && BUILD_WINDOWS.contains("\"tributary-windows-wasapi2-probe-v2\"")
            && BUILD_WINDOWS.contains("\"tributary-windows-runtime-probe-v2`n\"")
            && BUILD_WINDOWS.contains("\"tributary.exe=$(Get-WindowsProbeSha256 $application)\"")
            && BUILD_WINDOWS.contains("\"libgstwasapi2.dll=$(Get-WindowsProbeSha256 $plugin)\""),
        "the capability receipt must be versioned, external to the bundle, and hash-bound"
    );
    assert!(
        probe_success_gate < receipt_write && receipt_write < zip_boundary,
        "only a successful normal packaged probe may publish the receipt before artifacts"
    );
    assert_eq!(
        BUILD_WINDOWS[installer_only..installer_compile]
            .matches("Assert-WindowsWasapi2ProbeReceipt $sourceDir")
            .count(),
        2,
        "installer-only mode must verify the hash-bound capability before and after source checks"
    );
    assert!(
        WINDOWS_RUNTIME_PROBE.contains("bundled_factory(\"wasapi2sink\", &canonical_plugin_dir)?")
            && WINDOWS_RUNTIME_PROBE
                .contains("windows_audio::configure_wasapi2_sink(&wasapi2_sink)"),
        "the packaged runtime probe must verify dynamic WASAPI2 recovery"
    );
    assert!(
        WINDOWS_AUDIO.contains("property.flags().contains(glib::ParamFlags::WRITABLE)")
            && WINDOWS_AUDIO.contains("sink.set_property(\"continue-on-error\", true)")
            && WINDOWS_AUDIO.contains("DeviceChanged(changed) => Some(changed.device())")
            && WINDOWS_AUDIO.contains("error.matches(gst::ResourceError::Write)")
            && WINDOWS_AUDIO.contains("claim_warning_recovery(recovery_claimed)")
            && WINDOWS_AUDIO.contains("recovery_claimed.set(false)"),
        "the Windows audio path must feature-detect live switching and bound warning recovery"
    );
}

/// Guard the macOS package and probe contracts for the app-owned output route,
/// including its required plugins, native dependencies, and channel caps.
#[test]
fn macos_bundle_requires_app_owned_system_audio_output_support() {
    let manifest = manifest();
    let macos_dependencies = &manifest["target"]["cfg(target_os = \"macos\")"]["dependencies"];

    assert!(
        macos_dependencies["objc2-core-audio"].is_table()
            && macos_dependencies["block2"].is_table(),
        "CoreAudio output notifications must remain target-only macOS dependencies"
    );
    assert!(
        BUILD_MACOS.contains(
            "if ! macos_validate_audio_runtime_inventory \"$GST_PLUGIN_DEST\" \"$FRAMEWORKS_DIR\"; then"
        ) && MACOS_PACKAGE_POLICY.contains(
            "for plugin in libgstcoreelements libgstosxaudio libgstplayback libgstsoup; do"
        ),
        "the macOS bundle must fail closed when its explicit route elements are absent"
    );
    assert!(
        PLATFORM_RUNTIME.contains("gstreamer::ElementFactory::find(\"identity\").is_none()")
            && PLATFORM_RUNTIME
                .contains("required bundled GStreamer identity factory was not discovered")
            && PLATFORM_RUNTIME
                .contains("gstreamer::ElementFactory::find(\"capsfilter\").is_none()")
            && PLATFORM_RUNTIME
                .contains("required bundled GStreamer capsfilter factory was not discovered")
            && PLATFORM_RUNTIME
                .contains("gstreamer::ElementFactory::find(\"osxaudiosink\").is_none()")
            && PLATFORM_RUNTIME
                .contains("required bundled GStreamer osxaudiosink factory was not discovered"),
        "the signed macOS bundle must discover the complete route through its isolated runtime"
    );

    let configured_call = MACOS_AUDIO
        .find("let sink = match configured_sink_bin()")
        .expect("the app must construct its configured sink");
    let sink_publish = MACOS_AUDIO
        .find("playbin.set_property(\"audio-sink\", &sink.bin)")
        .expect("playbin must receive the configured sink");
    let configured_definition = MACOS_AUDIO
        .find("fn configured_sink_bin()")
        .expect("the configured sink constructor must exist");
    let cap_build = MACOS_AUDIO[configured_definition..]
        .find("let channel_caps = cap_raw_audio_channels(native_pad.pad_template_caps())")
        .map(|offset| configured_definition + offset)
        .expect("the channel guard must derive from the native template caps");
    let filter_build = MACOS_AUDIO[cap_build..]
        .find("ElementFactory::make(CHANNEL_FILTER_FACTORY)")
        .map(|offset| cap_build + offset)
        .expect("the app-owned route must construct its channel capsfilter");
    let filter_configure = MACOS_AUDIO[filter_build..]
        .find("channel_filter.set_property(\"caps\", &channel_caps)")
        .map(|offset| filter_build + offset)
        .expect("the capsfilter must receive the narrowed native template");
    let filter_link = MACOS_AUDIO[filter_configure..]
        .find("channel_filter.link(&native)")
        .map(|offset| filter_configure + offset)
        .expect("the channel guard must remain directly upstream of the native sink");
    let configured_return = MACOS_AUDIO[filter_link..]
        .find("Ok(ConfiguredSinkBin")
        .map(|offset| filter_link + offset)
        .expect("the configured sink must be returned");
    assert!(
        configured_call < sink_publish
            && configured_definition < cap_build
            && cap_build < filter_build
            && filter_build < filter_configure
            && filter_configure < filter_link
            && filter_link < configured_return
            && MACOS_AUDIO.contains("gst::PadProbeType::IDLE")
            && MACOS_AUDIO.contains("gst::PadProbeType::BLOCK_DOWNSTREAM")
            && MACOS_AUDIO.contains(
                "gst::PadProbeType::QUERY_DOWNSTREAM | gst::PadProbeType::PULL"
            )
            && MACOS_AUDIO_TESTS.contains("route_gate_stays_flow_blocking_until_removed")
            && !MACOS_AUDIO.contains("gst::Pad::query_default")
            && !MACOS_AUDIO_NATIVE.contains("gst::Pad::query_default")
            && MACOS_AUDIO_NATIVE
                .contains("sink.set_property(\"device\", CURRENT_DEFAULT_DEVICE)")
            && MACOS_AUDIO_NATIVE.contains("sink.sync_state_with_parent()"),
        "every app-owned sink must be filtered before publication, reopen on the full-width current default, and retain a safe guarded fallback"
    );
}

#[test]
fn windows_bundle_validates_the_completed_zip_and_ci_parser() {
    let build_windows = BUILD_WINDOWS.replace("\r\n", "\n");
    let windows_ci = workflow_job(CI_WORKFLOW, "build-windows");
    let archive = build_windows
        .find("Write-Info \"Creating zip archive...\"")
        .expect("the Windows ZIP boundary must exist");
    let archive_section = build_windows
        .find("# ── Zip Archive")
        .expect("the Windows ZIP section must exist");
    let final_component_assertion = build_windows[archive_section..]
        .find("Assert-WindowsBundleComponentPolicy $DIST")
        .map(|offset| archive_section + offset)
        .expect("the final dist tree must pass the filename/reparse policy");
    let final_pe_assertion = build_windows[archive_section..]
        .find("Assert-WindowsBundlePeImportPolicy $DIST $peImportInspector")
        .map(|offset| archive_section + offset)
        .expect("the final dist tree must pass a fresh PE import inspection");
    assert!(
        final_component_assertion < final_pe_assertion && final_pe_assertion < archive,
        "both final source-tree gates must run after the runtime probe and before ZIP creation"
    );
    let zip_creation = build_windows
        .find("Compress-Archive -Path $DIST -DestinationPath $zipPath")
        .expect("the ZIP creation call must remain recognizable");
    let zip_validation = build_windows
        .find("Assert-WindowsZipComponentPolicy $zipPath")
        .expect("the completed ZIP must be reopened for validation");
    assert!(
        zip_creation < zip_validation
            && build_windows.contains("[System.IO.Compression.ZipFile]::OpenRead")
            && build_windows.contains("Test-ForbiddenBundledRelativePath $entryPath"),
        "the completed ZIP entry names must pass the shared component policy"
    );
    assert!(
        build_windows.contains("function Assert-WindowsBundlePeImportPolicy")
            && build_windows.contains("$targetItems = @(Get-WindowsTreeMembersWithoutReparseTraversal $rootFull")
            && build_windows.contains("$stream.ReadByte() -ne 0x4D")
            && build_windows.contains("$stream.ReadByte() -ne 0x5A")
            && build_windows.contains("Invoke-BoundedPeImportBatch")
            && build_windows.contains(
                "Final PE import inspector returned an unsupported dependency spelling"
            )
            && build_windows.contains("$targetSnapshot.ContainsKey($finalPath)"),
        "the final gate must inspect every hidden DLL/DRV/EXE as bounded PE data, reject malformed imports, and detect a changing target set"
    );
    assert!(
        windows_ci.contains("name: Parse bundler with Windows PowerShell 5.1")
            && windows_ci.contains("if: matrix.arch == 'x86_64'")
            && windows_ci.contains("shell: powershell")
            && windows_ci.contains("System.Management.Automation.Language.Parser]::ParseFile")
            && windows_ci.contains("if (@($parseErrors).Count -gt 0)"),
        "Windows CI must prove that the bundler parses under inbox Windows PowerShell 5.1"
    );
}

#[test]
fn windows_artifacts_fail_closed_on_missing_application_resources() {
    let build_windows = BUILD_WINDOWS.replace("\r\n", "\n");
    let windows_ci = workflow_job(CI_WORKFLOW, "build-windows");
    let windows_release = workflow_job(RELEASE_WORKFLOW, "windows");

    let archive_section = build_windows
        .find("# ── Zip Archive")
        .expect("the Windows ZIP section must exist");
    let final_import_assertion = build_windows[archive_section..]
        .find("Assert-WindowsBundlePeImportPolicy $DIST $peImportInspector")
        .map(|offset| archive_section + offset)
        .expect("the final import gate must remain recognizable");
    let final_resource_assertion = build_windows[archive_section..]
        .find("Assert-WindowsApplicationResourceContract `")
        .map(|offset| archive_section + offset)
        .expect("the final executable resource gate must exist");
    let archive = build_windows
        .find("Write-Info \"Creating zip archive...\"")
        .expect("the Windows ZIP boundary must exist");
    assert!(
        final_import_assertion < final_resource_assertion && final_resource_assertion < archive,
        "the copied application must pass its resource contract after all writers and before ZIP creation"
    );

    let installer_only = build_windows
        .find("# ── Inno Setup only mode")
        .expect("the installer-only path must exist");
    let installer_resource_assertion = build_windows[installer_only..]
        .find("-Application (Join-Path $sourceDir \"tributary.exe\")")
        .map(|offset| installer_only + offset)
        .expect("installer-only mode must revalidate the application resources");
    let installer_compile = build_windows[installer_resource_assertion..]
        .find("& $iscc")
        .map(|offset| installer_resource_assertion + offset)
        .expect("the installer compiler invocation must remain recognizable");
    assert!(
        installer_resource_assertion < installer_compile,
        "a stale installer source tree must fail before Inno Setup runs"
    );

    for fragment in [
        "function Invoke-BoundedPeResourceInspection",
        "function Assert-WindowsApplicationResourceContract",
        "$arguments = '--coff-resources \"' + $Application + '\"'",
        "$outputByteLimit = 8388608",
        "$processDeadlineMs = 45000",
        "\"3\" = \"ICON\"",
        "\"14\" = \"GROUP_ICON\"",
        "\"16\" = \"VERSIONINFO\"",
        "\"3\" = 6",
        "\"14\" = 1",
        "\"16\" = 1",
        "DataSize:",
        "Name:\\s*\\(ID\\s+([0-9]+)\\)",
        "$groupIconBytes.Add(",
        "$groupIconBytes.Count -ne [int64]$groupIconDeclaredSize",
        "$groupIconReserved -ne 0 -or $groupIconType -ne 1",
        "$groupIconEntryCount -ne 6",
        "$groupIconPayload.Length -ne $expectedGroupIconSize",
        "$groupIconResourceIds.ContainsKey($iconResourceIdKey)",
        "-not $iconDataSizes.ContainsKey($iconResourceIdKey)",
        "[uint64]$bytesInResource -ne [uint64]$iconDataSizes[$iconResourceIdKey]",
        "$groupIconResourceIds.Count -ne $iconDataSizes.Count",
        "[System.Diagnostics.FileVersionInfo]::GetVersionInfo",
        "$versionInfo.ProductName -cne \"Tributary\"",
        "$versionInfo.FileVersion -cne $ExpectedVersion",
        "$finalSnapshot -ne $applicationSnapshot",
    ] {
        assert!(
            build_windows.contains(fragment),
            "the Windows application-resource gate is missing its contract: {fragment}"
        );
    }

    for (workflow, label) in [(windows_ci, "CI"), (windows_release, "release")] {
        assert!(
            workflow.contains("arch: x86_64")
                && workflow.contains("arch: aarch64")
                && workflow.contains("name: Bundle DLLs, validate app resources, and create zip")
                && workflow.contains("pwsh -File scripts/build-windows.ps1"),
            "the shared fail-closed bundler must run for both {label} Windows architectures"
        );
    }
}

#[test]
fn windows_resources_are_linked_to_the_application_binary() {
    let manifest = manifest();
    let windows_build_dependencies =
        &manifest["target"]["cfg(target_os = \"windows\")"]["build-dependencies"];

    assert_eq!(
        windows_build_dependencies["winresource"].as_str(),
        Some("0.1"),
        "winresource must remain the canonical dynamic icon/version resource generator"
    );
    assert_eq!(
        windows_build_dependencies["embed-resource"].as_str(),
        Some("3.0"),
        "embed-resource must provide mixed-package binary-scoped linkage"
    );
    for fragment in [
        "res.write_resource_file(&resource_file)",
        "embed_resource::compile_for(&resource_file, [\"tributary\"], embed_resource::NONE)",
        ".manifest_required()",
        "manifest_dir.join(\"data/tributary.ico\")",
    ] {
        assert!(
            BUILD_SCRIPT.contains(fragment),
            "Windows resource build is missing its binary-scoped contract: {fragment}"
        );
    }
    assert!(
        !BUILD_SCRIPT.contains("res.compile()"),
        "winresource's package-wide link directive must not return while a library target exists"
    );
}

#[test]
fn rust_api_features_meet_the_supported_native_runtime_floors() {
    let manifest = manifest();

    assert_eq!(dependency_api_floor(&manifest, "gtk", (4, 16)), "4.16");
    assert_eq!(dependency_api_floor(&manifest, "adw", (1, 6)), "1.6");
}

#[test]
fn debian_runtime_floors_match_the_enabled_api_levels() {
    let manifest = manifest();
    let gtk_floor = dependency_api_floor(&manifest, "gtk", (4, 16));
    let adw_floor = dependency_api_floor(&manifest, "adw", (1, 6));
    let depends = manifest["package"]["metadata"]["deb"]["depends"]
        .as_str()
        .expect("package.metadata.deb.depends must be a string");
    let entries: Vec<_> = depends.split(',').map(str::trim).collect();

    let gtk_expected = format!("libgtk-4-1 (>= {gtk_floor})");
    let adw_expected = format!("libadwaita-1-0 (>= {adw_floor})");
    assert_eq!(
        entries.first(),
        Some(&"$auto"),
        "cargo-deb must derive the linked-library floors, glibc included, from the binary"
    );
    assert_exact_constraint(
        &entries,
        "libgtk-4-1",
        &gtk_expected,
        "Cargo.toml package.metadata.deb.depends",
    );
    assert_exact_constraint(
        &entries,
        "libadwaita-1-0",
        &adw_expected,
        "Cargo.toml package.metadata.deb.depends",
    );
}

#[test]
fn debian_description_is_short_text_rather_than_the_readme() {
    let manifest = manifest();
    let description = manifest["package"]["metadata"]["deb"]["extended-description"]
        .as_str()
        .expect(
            "package.metadata.deb.extended-description must be set, or cargo-deb uses the README",
        );
    assert!(
        !description.trim().is_empty()
            && description.len() < 400
            && !description.contains('#')
            && !description.contains("]("),
        "the .deb extended description must be a short plain paragraph: {description:?}"
    );
}

#[test]
fn copr_builds_carry_bare_release_versions() {
    let packit: serde_yaml::Value =
        serde_yaml::from_str(PACKIT_CONFIG).expect(".packit.yaml must parse");
    assert_eq!(
        packit["upstream_tag_template"].as_str(),
        Some("v{version}"),
        "Packit must strip the tag's v, or rpmvercmp ranks every COPR build below the release RPM"
    );
    let spec_version = RPM_SPEC
        .lines()
        .find_map(|line| line.strip_prefix("Version:"))
        .map(str::trim)
        .expect("the RPM spec must declare a Version");
    assert!(
        spec_version.starts_with(|character: char| character.is_ascii_digit()),
        "the RPM spec Version must be a bare version, not a tag: {spec_version}"
    );
}

#[test]
fn generated_rpm_runtime_floors_match_the_enabled_api_levels() {
    let manifest = manifest();
    let gtk_expected = format!(">= {}", dependency_api_floor(&manifest, "gtk", (4, 16)));
    let adw_expected = format!(">= {}", dependency_api_floor(&manifest, "adw", (1, 6)));
    let requires = manifest["package"]["metadata"]["generate-rpm"]["requires"]
        .as_table()
        .expect("package.metadata.generate-rpm.requires must be a table");

    assert_eq!(requires["gtk4"].as_str(), Some(gtk_expected.as_str()));
    assert_eq!(requires["libadwaita"].as_str(), Some(adw_expected.as_str()));
}

#[test]
fn handwritten_rpm_build_and_runtime_floors_match_the_enabled_api_levels() {
    let manifest = manifest();
    let gtk_floor = dependency_api_floor(&manifest, "gtk", (4, 16));
    let adw_floor = dependency_api_floor(&manifest, "adw", (1, 6));
    let runtime: Vec<_> = RPM_SPEC
        .lines()
        .filter_map(|line| line.strip_prefix("Requires:"))
        .map(str::trim)
        .collect();
    let build: Vec<_> = RPM_SPEC
        .lines()
        .filter_map(|line| line.strip_prefix("BuildRequires:"))
        .map(str::trim)
        .collect();

    let gtk_runtime = format!("gtk4 >= {gtk_floor}");
    let adw_runtime = format!("libadwaita >= {adw_floor}");
    let gtk_build = format!("pkgconfig(gtk4) >= {gtk_floor}");
    let adw_build = format!("pkgconfig(libadwaita-1) >= {adw_floor}");
    assert_exact_constraint(&runtime, "gtk4", &gtk_runtime, "RPM Requires");
    assert_exact_constraint(&runtime, "libadwaita", &adw_runtime, "RPM Requires");
    assert_exact_constraint(&build, "pkgconfig(gtk4)", &gtk_build, "RPM BuildRequires");
    assert_exact_constraint(
        &build,
        "pkgconfig(libadwaita-1)",
        &adw_build,
        "RPM BuildRequires",
    );
}

#[test]
fn arch_runtime_floors_match_the_enabled_api_levels() {
    let manifest = manifest();
    let gtk_expected = format!("gtk4>={}", dependency_api_floor(&manifest, "gtk", (4, 16)));
    let adw_expected = format!(
        "libadwaita>={}",
        dependency_api_floor(&manifest, "adw", (1, 6))
    );
    let dependencies = shell_array(ARCH_PKGBUILD, "depends");

    assert_exact_constraint(&dependencies, "gtk4", &gtk_expected, "PKGBUILD depends");
    assert_exact_constraint(
        &dependencies,
        "libadwaita",
        &adw_expected,
        "PKGBUILD depends",
    );
}

#[test]
fn desktop_exec_passes_all_opened_uris_to_tributary() {
    assert_eq!(desktop_value("Exec"), "tributary %U");
}

#[test]
fn desktop_categories_include_the_required_audio_video_main_category() {
    let categories: Vec<_> = desktop_value("Categories")
        .split(';')
        .filter(|category| !category.is_empty())
        .collect();

    assert_exact_constraint(
        &categories,
        "AudioVideo",
        "AudioVideo",
        "desktop Categories",
    );
}

#[test]
fn ci_compile_proves_the_exact_declared_msrv() {
    let manifest = manifest();
    let rust_version = manifest["package"]["rust-version"]
        .as_str()
        .expect("package.rust-version must be a string");
    let rust_release = format!("{rust_version}.0");
    let toolchain_manifest: Value =
        toml::from_str(RUST_TOOLCHAIN_MANIFEST).expect("rust-toolchain.toml must parse");
    let normalized_workflow = CI_WORKFLOW.replace("\r\n", "\n");
    let msrv_job = workflow_job(&normalized_workflow, "msrv");
    let crlf_workflow = normalized_workflow.lines().collect::<Vec<_>>().join("\r\n");
    let crlf_msrv_job = workflow_job(&crlf_workflow, "msrv");

    assert!(
        rust_version.split_once('.').is_some_and(
            |(major, minor)| major.parse::<u32>().is_ok() && minor.parse::<u32>().is_ok()
        ),
        "package.rust-version must use canonical X.Y form"
    );
    assert!(
        crlf_msrv_job.contains("name: MSRV\r\n"),
        "CI workflow contract checks must accept Windows CRLF checkouts"
    );
    assert!(
        msrv_job.contains("name: MSRV\n")
            && !msrv_job.contains(&format!("name: MSRV ({rust_version})")),
        "CI job name must remain stable for branch rules and GasCity"
    );
    assert!(
        toolchain_manifest["toolchain"]["channel"].as_str() == Some(&rust_release)
            && msrv_job.contains(&format!(
                "uses: dtolnay/rust-toolchain@{} # master",
                rust_toolchain_action_sha()
            ))
            && msrv_job.contains(&format!("toolchain: {rust_release}")),
        "the compiler manifest and CI must install the declared release through one immutable action commit"
    );
    assert!(
        msrv_job.contains("run: cargo check --all-targets --locked"),
        "CI must compile-check every target against the committed lockfile"
    );
    assert!(
        README.contains(&format!("Rust {rust_version}+"))
            && README.contains(&format!("toolchain install {rust_release}"))
            && README.contains(&format!("cargo +{rust_release} llvm-cov"))
            && README.contains(&format!("pinned to Rust {rust_release}")),
        "README prerequisites and coverage commands must match the declared MSRV"
    );
}

#[test]
fn seaorm_runtime_and_migration_dependencies_move_as_one_unit() {
    let manifest = manifest();
    assert_eq!(
        manifest["dependencies"]["sea-orm"]["version"],
        manifest["dependencies"]["sea-orm-migration"]["version"],
        "SeaORM runtime and migration manifest requirements must match"
    );

    assert_eq!(
        locked_version(ROOT_LOCK, "sea-orm"),
        locked_version(ROOT_LOCK, "sea-orm-migration"),
        "Cargo.lock must resolve SeaORM runtime and migration to one version"
    );
}

#[test]
fn tls_compiles_only_the_aws_lc_rs_crypto_provider() {
    let dependencies = &manifest()["dependencies"];
    let features = |name: &str| -> Vec<String> {
        dependencies[name]["features"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} must list its features"))
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };

    assert_eq!(features("rustls"), ["aws_lc_rs"]);
    assert_eq!(
        dependencies["rustls"]["default-features"].as_bool(),
        Some(false),
        "rustls defaults must not re-enable a provider implicitly"
    );
    assert!(features("reqwest")
        .iter()
        .any(|feature| feature == "rustls"));
    for name in ["sea-orm", "sea-orm-migration"] {
        let features = features(name);
        assert!(
            features.iter().any(|feature| feature == "runtime-tokio")
                && !features.iter().any(|feature| feature.contains("tls")),
            "SQLite needs no TLS, so {name} must use the plain tokio runtime: {features:?}"
        );
    }
}

#[test]
fn fuzz_harness_shares_the_root_lockfile_without_joining_default_builds() {
    let workspace = &manifest()["workspace"];
    assert_eq!(
        workspace["members"],
        Value::Array(vec![".".into(), "fuzz".into()])
    );
    assert_eq!(
        workspace["default-members"],
        Value::Array(vec![".".into()]),
        "plain cargo builds and tests must stay scoped to the application"
    );
    assert!(
        !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fuzz/Cargo.lock")
            .exists(),
        "the fuzz harness must resolve through the root Cargo.lock only"
    );
}

#[test]
// The assertions form one policy contract: splitting them would obscure
// whether grouping and auto-merge exclusions remain mutually consistent.
// #lizard forgives
fn dependabot_groups_coupled_updates_and_excludes_toolchains_from_automerge() {
    let config: serde_yaml::Value =
        serde_yaml::from_str(DEPENDABOT_CONFIG).expect("dependabot.yml must parse");
    assert_eq!(config["version"].as_u64(), Some(2));

    let root = dependabot_update(&config, "cargo", "/");
    let root_groups = root["groups"]
        .as_mapping()
        .expect("root Cargo groups must be a mapping");
    assert!(
        !root_groups.is_empty(),
        "root Cargo groups must not be empty"
    );
    let seaorm = &root["groups"]["seaorm"];
    assert_eq!(
        yaml_string_list(seaorm, "patterns"),
        ["sea-orm", "sea-orm-migration"]
    );
    assert!(
        seaorm.get("update-types").is_none(),
        "the SeaORM pair must stay grouped for majors as well as routine updates"
    );
    let seaorm_security = &root["groups"]["seaorm-security"];
    assert_eq!(
        seaorm_security["applies-to"].as_str(),
        Some("security-updates")
    );
    assert_eq!(
        yaml_string_list(seaorm_security, "patterns"),
        ["sea-orm", "sea-orm-migration"]
    );

    let routine_cargo = &root["groups"]["cargo-minor-and-patch"];
    assert_eq!(
        yaml_string_list(routine_cargo, "update-types"),
        ["minor", "patch"]
    );
    assert_eq!(
        yaml_string_list(routine_cargo, "exclude-patterns"),
        ["sea-orm", "sea-orm-migration"]
    );

    let compiler = dependabot_update(&config, "rust-toolchain", "/.github");
    assert_eq!(compiler["open-pull-requests-limit"].as_u64(), Some(1));

    let actions = dependabot_update(&config, "github-actions", "/");
    actions["groups"]
        .as_mapping()
        .expect("Actions groups must be a mapping");
    let toolchain = &actions["groups"]["rust-toolchain"];
    assert_eq!(
        yaml_string_list(toolchain, "patterns"),
        ["dtolnay/rust-toolchain"]
    );
    assert!(
        toolchain.get("update-types").is_none() && actions.get("ignore").is_none(),
        "rust-toolchain action-code updates must remain enabled at every level"
    );
    let routine_actions = &actions["groups"]["actions-minor-and-patch"];
    assert_eq!(
        yaml_string_list(routine_actions, "exclude-patterns"),
        ["dtolnay/rust-toolchain", "dependabot/fetch-metadata"]
    );
    let metadata_action = &actions["groups"]["dependabot-metadata"];
    assert_eq!(
        yaml_string_list(metadata_action, "patterns"),
        ["dependabot/fetch-metadata"]
    );
    assert_eq!(
        metadata_action["applies-to"].as_str(),
        Some("version-updates")
    );
    let metadata_action_security = &actions["groups"]["dependabot-metadata-security"];
    assert_eq!(
        yaml_string_list(metadata_action_security, "patterns"),
        ["dependabot/fetch-metadata"]
    );
    assert_eq!(
        metadata_action_security["applies-to"].as_str(),
        Some("security-updates")
    );
}

fn dependabot_automerge_workflow() -> serde_yaml::Value {
    serde_yaml::from_str(DEPENDABOT_AUTOMERGE).expect("Dependabot auto-merge workflow must parse")
}

#[test]
fn dependabot_automerge_inspection_and_metadata_stay_read_only_and_head_bound() {
    let workflow = dependabot_automerge_workflow();
    assert!(
        workflow["permissions"]
            .as_mapping()
            .is_some_and(serde_yaml::Mapping::is_empty),
        "the workflow default token must have no permissions"
    );
    let inspect = &workflow["jobs"]["inspect_changed_files"];
    assert_eq!(
        inspect["permissions"]["pull-requests"].as_str(),
        Some("read")
    );
    assert!(
        inspect["permissions"].get("contents").is_none(),
        "changed-file inspection must not receive content write permission"
    );
    let inspect_steps = inspect["steps"]
        .as_sequence()
        .expect("changed-file inspection steps must be a sequence");
    assert!(
        inspect_steps
            .first()
            .is_some_and(|step| step.get("uses").is_none()),
        "changed-file and exact-head denial must be inline and action-free"
    );
    assert!(
        inspect_steps.iter().any(|step| {
            step.get("uses").and_then(serde_yaml::Value::as_str)
                == Some("dependabot/fetch-metadata@25dd0e34f4fe68f24cc83900b1fe3fe149efef98")
                && step.get("if").and_then(serde_yaml::Value::as_str)
                    == Some("steps.pre_metadata_head.outputs.matches == 'true'")
        }),
        "metadata extraction must run only after a fresh read-only exact-head preflight"
    );
}

#[test]
// These assertions jointly prove one privileged boundary and should fail as a
// unit if an action, permission, concurrency rule, or exact-head guard regresses.
// #lizard forgives
fn dependabot_automerge_writer_is_action_free_concurrent_and_exact_head_guarded() {
    let workflow = dependabot_automerge_workflow();
    let writer = &workflow["jobs"]["dependabot-automerge"];
    assert_eq!(writer["needs"].as_str(), Some("inspect_changed_files"));
    assert_eq!(writer["permissions"]["contents"].as_str(), Some("write"));
    assert_eq!(
        writer["permissions"]["pull-requests"].as_str(),
        Some("write")
    );
    assert!(
        writer["if"]
            .as_str()
            .is_some_and(|condition| condition.contains(
                "needs.inspect_changed_files.outputs.privileged_workflow_unchanged == 'true'"
            )),
        "the write job must depend on an affirmative read-only inspection result"
    );
    let writer_steps = writer["steps"]
        .as_sequence()
        .expect("write job steps must be a sequence");
    assert!(
        writer_steps.iter().all(|step| step.get("uses").is_none()),
        "the write-capable job must remain third-party-action-free"
    );
    assert_eq!(
        writer_steps.len(),
        1,
        "the write-capable job must contain only the guarded merge command"
    );
    assert_eq!(
        workflow["concurrency"]["cancel-in-progress"].as_bool(),
        Some(true),
        "a newer revision of one PR must cancel its stale automation run"
    );
    assert!(
        workflow["concurrency"]["group"]
            .as_str()
            .is_some_and(|group| group.contains("github.event.pull_request.number")),
        "workflow concurrency must be scoped to the exact pull request"
    );

    assert!(
        DEPENDABOT_AUTOMERGE.contains("pull_request:")
            && !DEPENDABOT_AUTOMERGE.contains("\non: pull_request_target\n")
            && !DEPENDABOT_AUTOMERGE.contains("actions/checkout")
            && DEPENDABOT_AUTOMERGE.contains("gh api --paginate")
            && DEPENDABOT_AUTOMERGE.contains("github.event.pull_request.changed_files")
            && DEPENDABOT_AUTOMERGE.contains("github.event.pull_request.head.sha")
            && DEPENDABOT_AUTOMERGE.contains("observed_head_before")
            && DEPENDABOT_AUTOMERGE.contains("observed_head_after")
            && DEPENDABOT_AUTOMERGE.contains("pre_metadata_head")
            && DEPENDABOT_AUTOMERGE.contains("metadata_head")
            && DEPENDABOT_AUTOMERGE.contains("observed_head")
            && DEPENDABOT_AUTOMERGE.contains("--match-head-commit")
            && DEPENDABOT_AUTOMERGE.contains(".previous_filename")
            && DEPENDABOT_AUTOMERGE.contains("observed_changed_files")
            && DEPENDABOT_AUTOMERGE.contains(
                "dependabot/fetch-metadata@25dd0e34f4fe68f24cc83900b1fe3fe149efef98"
            )
            && !DEPENDABOT_AUTOMERGE.contains("dependabot/fetch-metadata@v3")
            && DEPENDABOT_AUTOMERGE
                .contains("\".github/workflows/dependabot-automerge.yml\"")
            && DEPENDABOT_AUTOMERGE.contains("github.actor == 'dependabot[bot]'")
            && DEPENDABOT_AUTOMERGE
                .contains("github.event.pull_request.user.login == 'dependabot[bot]'")
            && DEPENDABOT_AUTOMERGE.contains("github.repository == 'jm2/tributary'")
            && DEPENDABOT_AUTOMERGE.contains(
                "package_ecosystem: ${{ steps.meta.outputs.package-ecosystem }}"
            )
            && DEPENDABOT_AUTOMERGE.contains(
                "needs.inspect_changed_files.outputs.package_ecosystem != 'rust-toolchain'"
            )
            && DEPENDABOT_AUTOMERGE.contains(
                "!contains(needs.inspect_changed_files.outputs.dependency_names, 'dtolnay/rust-toolchain')"
            )
            && DEPENDABOT_AUTOMERGE.contains(
                "!contains(needs.inspect_changed_files.outputs.dependency_names, 'dependabot/fetch-metadata')"
            ),
        "Dependabot automation must be pinned, checkout-free, exact-head API-preflighted, narrowly admitted, race-contained, mixed-path self-update-safe, and refuse toolchain auto-merge"
    );
}

#[test]
fn dependabot_automerge_admits_patch_updates_only() {
    let workflow = dependabot_automerge_workflow();
    let condition = workflow["jobs"]["dependabot-automerge"]["if"]
        .as_str()
        .expect("the write job must have an admission condition");
    assert!(
        condition.contains(
            "needs.inspect_changed_files.outputs.update_type == 'version-update:semver-patch'"
        ) && !condition.contains("semver-minor")
            && !condition.contains("semver-major"),
        "only semver-patch updates may auto-merge: a 0.x minor bump is a breaking release"
    );
}

#[test]
fn dependabot_automerge_is_disabled_by_a_non_dependabot_push() {
    let workflow = dependabot_automerge_workflow();
    let disarm = &workflow["jobs"]["disarm_after_foreign_push"];
    let condition = disarm["if"]
        .as_str()
        .expect("the disarm job must have a trigger condition");
    for clause in [
        "github.event.action == 'synchronize'",
        "github.actor != 'dependabot[bot]'",
        "github.event.pull_request.user.login == 'dependabot[bot]'",
        "github.repository == 'jm2/tributary'",
    ] {
        assert!(
            condition.contains(clause),
            "disarm condition must require {clause}"
        );
    }
    assert!(
        disarm.get("needs").is_none(),
        "disarming must not wait on the inspection job, which skips non-Dependabot pushes"
    );
    assert_eq!(disarm["permissions"]["contents"].as_str(), Some("write"));
    assert_eq!(
        disarm["permissions"]["pull-requests"].as_str(),
        Some("write")
    );
    let steps = disarm["steps"]
        .as_sequence()
        .expect("disarm job steps must be a sequence");
    assert!(
        steps.len() == 1 && steps[0].get("uses").is_none(),
        "the write-capable disarm job must be one action-free step"
    );
    let script = steps[0]["run"]
        .as_str()
        .expect("disarm step must run a script");
    assert!(
        script.contains("--json autoMergeRequest")
            && script.contains("gh pr merge --disable-auto \"${PR_URL}\""),
        "the disarm step must read live auto-merge state and disable it"
    );
}

fn repository_workflow_names() -> (std::path::PathBuf, Vec<String>) {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflows_dir = manifest_dir.join(".github/workflows");
    let mut workflows = std::fs::read_dir(&workflows_dir)
        .expect("the GitHub workflow directory must be readable")
        .map(|entry| {
            let entry = entry.expect("every GitHub workflow entry must be readable");
            assert!(
                entry
                    .file_type()
                    .expect("every GitHub workflow type must be readable")
                    .is_file(),
                "the workflow directory must contain only regular files"
            );
            entry
                .file_name()
                .into_string()
                .expect("workflow file names must be UTF-8")
        })
        .collect::<Vec<_>>();
    workflows.sort();
    (workflows_dir, workflows)
}

fn assert_retired_review_providers_absent(label: &str, source: &str) {
    let forbidden_provider_tokens = [
        ["clau", "de"].concat(),
        ["anth", "ropic"].concat(),
        ["co", "dex"].concat(),
        ["open", "ai"].concat(),
    ];
    let source = source.to_ascii_lowercase();
    assert!(
        forbidden_provider_tokens
            .iter()
            .all(|token| !source.contains(token)),
        "{label} must not restore a retired AI reviewer provider"
    );
}

#[test]
fn hosted_ai_reviewer_remains_decommissioned() {
    let (workflows_dir, workflows) = repository_workflow_names();
    assert_eq!(
        workflows,
        [
            "android.yml",
            "bundled-libraries.yml",
            "ci.yml",
            "dependabot-automerge.yml",
            "fuzz.yml",
            "release.yml",
            "security-audit.yml"
        ],
        "the complete workflow set must stay explicit; review every addition"
    );

    for workflow in &workflows {
        let source = std::fs::read_to_string(workflows_dir.join(workflow))
            .unwrap_or_else(|error| panic!("workflow {workflow} must be readable text: {error}"));
        assert_retired_review_providers_absent(&format!("workflow {workflow}"), &source);
    }
    assert_retired_review_providers_absent("refinery policy", REFINERY_CONFIG);

    assert!(
        REFINERY_CONFIG.contains("GLM 5.3 reviewer")
            && REFINERY_CONFIG
                .contains("Repository-owned AI review workflows are deliberately absent")
            && REFINERY_CONFIG.contains("not GitHub Actions"),
        "refinery policy must bind operational review to the local reviewer, not GitHub Actions"
    );
}

#[test]
fn ci_coverage_is_pinned_comprehensive_and_threshold_gated() {
    let manifest = manifest();
    let rust_version = manifest["package"]["rust-version"]
        .as_str()
        .expect("package.rust-version must be a string");
    let coverage_job = workflow_job(CI_WORKFLOW, "coverage");
    let minimum: f64 = COVERAGE_BASELINE
        .trim()
        .parse()
        .expect("coverage-baseline.txt must contain one numeric percentage");

    assert!(
        (0.0..=100.0).contains(&minimum) && minimum > 0.0,
        "the line-coverage baseline must be a meaningful percentage"
    );
    assert!(
        coverage_job.contains("name: Coverage (Linux x86_64)"),
        "CI must expose one comparable aggregate coverage gate"
    );
    assert!(
        coverage_job.contains(&format!(
            "uses: dtolnay/rust-toolchain@{} # master",
            rust_toolchain_action_sha()
        )) && coverage_job.contains(&format!("toolchain: {rust_version}.0")),
        "coverage must use the declared Rust release through the immutable action commit"
    );
    assert!(
        coverage_job.contains("components: llvm-tools-preview"),
        "coverage must install the matching LLVM coverage tools"
    );
    assert!(
        coverage_job.contains("cargo install cargo-llvm-cov --version 0.8.7 --locked"),
        "coverage must pin cargo-llvm-cov and its dependency resolution"
    );
    assert!(
        coverage_job.contains(
            "cargo llvm-cov --all-targets --all-features --locked --html --output-dir coverage --fail-under-lines \"$minimum\""
        ),
        "coverage must execute every host target and feature before enforcing the line floor"
    );
    assert!(
        coverage_job.contains("coverage_status=0")
            && coverage_job.contains("|| coverage_status=$?")
            && coverage_job.contains("cargo llvm-cov report --summary-only")
            && coverage_job.contains("exit \"$coverage_status\""),
        "coverage must print the exact measured summary without masking the test or threshold status"
    );
    assert!(
        coverage_job.contains("coverage-baseline.txt"),
        "the CI threshold must come from the reviewed baseline file"
    );
    assert!(
        coverage_job.contains("if: always()")
            && coverage_job.contains("path: coverage/")
            && coverage_job.contains("if-no-files-found: error"),
        "the HTML upload must run after failure and reject a missing report"
    );
    assert!(
        coverage_job.contains("xorg-x11-server-Xvfb")
            && coverage_job.contains("TRIBUTARY_GTK_GATE: require")
            && coverage_job.contains("xvfb-run -a"),
        "coverage must run the GTK widget tests on a virtual display instead of skipping them"
    );
    assert!(
        !CI_WORKFLOW.contains("--ignore-filename-regex"),
        "the only CI coverage report must not hide source areas"
    );
}

fn ci_jobs() -> serde_yaml::Mapping {
    let ci: serde_yaml::Value = serde_yaml::from_str(CI_WORKFLOW).expect("ci.yml must parse");
    ci["jobs"]
        .as_mapping()
        .expect("CI jobs must be a mapping")
        .clone()
}

#[test]
fn ci_security_audit_runs_only_the_advisory_audit() {
    let jobs = ci_jobs();
    let audit = &jobs["audit"];
    assert_eq!(audit["name"].as_str(), Some("Security Audit"));
    let commands: Vec<_> = audit["steps"]
        .as_sequence()
        .expect("audit steps must be a sequence")
        .iter()
        .filter_map(|step| step.get("run").and_then(serde_yaml::Value::as_str))
        .collect();
    assert_eq!(
        commands,
        [
            "cargo install cargo-audit --locked --version 0.22.2",
            "cargo audit"
        ],
        "policy scripts belong in Repository Policy, not the required audit check"
    );
    assert_eq!(
        jobs["repository-policy"]["name"].as_str(),
        Some("Repository Policy")
    );
}

#[test]
fn ci_runs_windows_tests_natively_on_both_architectures() {
    let jobs = ci_jobs();
    let windows = &jobs["build-windows"];
    let aarch64 = windows["strategy"]["matrix"]["include"]
        .as_sequence()
        .expect("the Windows matrix must list its architectures")
        .iter()
        .find(|leg| leg["arch"].as_str() == Some("aarch64"))
        .expect("the Windows matrix must build aarch64");
    assert_eq!(
        aarch64["runner"].as_str(),
        Some("windows-11-arm"),
        "Windows aarch64 must build on a native runner so its tests can execute"
    );
    let tests = windows["steps"]
        .as_sequence()
        .expect("Windows steps must be a sequence")
        .iter()
        .find(|step| step["name"].as_str() == Some("Run tests"))
        .expect("the Windows job must run the test suite");
    assert!(
        tests.get("if").is_none(),
        "the Windows test step must run on every architecture"
    );
}

#[test]
fn ci_documentation_only_changes_still_report_every_platform_check() {
    let jobs = ci_jobs();
    let android = android_workflow();
    let fail_open_gate = "${{ !cancelled() && needs.changes.outputs.code != 'false' }}";
    let mut expanded_matrix_names = Vec::new();
    for (id, job) in &jobs {
        let id = id.as_str().expect("CI job IDs must be strings");
        if job["needs"].as_str() == Some("changes") && id != "docs-only-platforms" {
            assert_eq!(
                job["if"].as_str(),
                Some(fail_open_gate),
                "{id} must skip only for documentation-only changes and run if detection fails"
            );
        }
        // A called workflow's jobs report as "<caller's name> / <job's name>",
        // and GitHub uses the job ID when the caller has no name.
        let (called, prefix): (Vec<&serde_yaml::Value>, String) = match job["uses"].as_str() {
            Some("./.github/workflows/android.yml") => (
                android["jobs"]
                    .as_mapping()
                    .expect("android.yml jobs must be a mapping")
                    .values()
                    .collect(),
                format!("{} / ", job["name"].as_str().unwrap_or(id)),
            ),
            Some(other) => panic!("{id} calls {other}, whose checks this test doesn't know"),
            None => (vec![job], String::new()),
        };
        for job in called {
            let Some(include) = job["strategy"]["matrix"]["include"].as_sequence() else {
                continue;
            };
            let name = job["name"].as_str().expect("matrix jobs must be named");
            for entry in include {
                let arch = entry["arch"]
                    .as_str()
                    .expect("matrix entries must name an arch");
                let name = name.replace("${{ matrix.arch }}", arch);
                expanded_matrix_names.push(format!("{prefix}{name}"));
            }
        }
    }

    let stand_ins = &jobs["docs-only-platforms"];
    assert_eq!(
        stand_ins["if"].as_str(),
        Some("needs.changes.outputs.code == 'false'")
    );
    let mut stand_in_names = yaml_string_list(&stand_ins["strategy"]["matrix"], "check");
    stand_in_names.sort();
    expanded_matrix_names.sort();
    assert_eq!(
        stand_in_names, expanded_matrix_names,
        "a skipped matrix job loses its per-platform check names, so each needs a stand-in"
    );
}

#[test]
fn workflow_checkouts_do_not_persist_the_token() {
    let (workflows_dir, workflows) = repository_workflow_names();
    for workflow in &workflows {
        let source = std::fs::read_to_string(workflows_dir.join(workflow))
            .unwrap_or_else(|error| panic!("workflow {workflow} must be readable: {error}"));
        let parsed: serde_yaml::Value = serde_yaml::from_str(&source)
            .unwrap_or_else(|error| panic!("workflow {workflow} must parse: {error}"));
        let jobs = parsed["jobs"]
            .as_mapping()
            .unwrap_or_else(|| panic!("workflow {workflow} jobs must be a mapping"));
        for (id, job) in jobs {
            for step in job["steps"].as_sequence().into_iter().flatten() {
                let is_checkout = step["uses"]
                    .as_str()
                    .is_some_and(|action| action.starts_with("actions/checkout@"));
                assert!(
                    !is_checkout || step["with"]["persist-credentials"].as_bool() == Some(false),
                    "{workflow} job {id:?}: no job pushes, so checkouts must not keep the token"
                );
            }
        }
    }
}

#[test]
fn workflow_actions_are_pinned_to_full_commit_shas() {
    let (workflows_dir, workflows) = repository_workflow_names();
    let mut toolchain_installs = 0;
    for workflow in &workflows {
        let source = std::fs::read_to_string(workflows_dir.join(workflow))
            .unwrap_or_else(|error| panic!("workflow {workflow} must be readable: {error}"));
        for line in source.lines() {
            let Some(action) = line
                .trim_start()
                .trim_start_matches("- ")
                .strip_prefix("uses:")
            else {
                continue;
            };
            let reference = action.split('#').next().unwrap_or_default().trim();
            if reference.starts_with("./") {
                continue; // a workflow of this same commit
            }
            let (name, revision) = reference
                .rsplit_once('@')
                .unwrap_or_else(|| panic!("{workflow}: `{reference}` must name a revision"));
            assert!(
                revision.len() == 40
                    && revision
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "{workflow}: `{reference}` must pin a full commit SHA, not a movable tag or branch"
            );
            if name == "dtolnay/rust-toolchain" {
                toolchain_installs += 1;
                assert_eq!(
                    revision,
                    rust_toolchain_action_sha(),
                    "{workflow}: every toolchain install must use the one reviewed action commit"
                );
            }
        }
    }
    assert!(
        toolchain_installs > 0,
        "the action scan must see the toolchain installs"
    );
}

fn release_workflow() -> serde_yaml::Value {
    serde_yaml::from_str(RELEASE_WORKFLOW).expect("release.yml must parse")
}

fn android_workflow() -> serde_yaml::Value {
    serde_yaml::from_str(ANDROID_WORKFLOW).expect("android.yml must parse")
}

fn step_named<'a>(job: &'a serde_yaml::Value, name: &str) -> &'a serde_yaml::Value {
    job["steps"]
        .as_sequence()
        .into_iter()
        .flatten()
        .find(|step| step["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no step is named {name:?}"))
}

fn workflow_steps(workflow: &serde_yaml::Value) -> impl Iterator<Item = &serde_yaml::Value> {
    workflow["jobs"]
        .as_mapping()
        .expect("workflow jobs must be a mapping")
        .values()
        .flat_map(|job| job["steps"].as_sequence().into_iter().flatten())
}

#[test]
fn release_builds_use_one_exact_stable_toolchain() {
    let workflow = release_workflow();
    let toolchain = workflow["env"]["RUST_RELEASE_TOOLCHAIN"]
        .as_str()
        .expect("release.yml must pin RUST_RELEASE_TOOLCHAIN as a string");
    let release: Vec<u32> = toolchain
        .split('.')
        .map(|part| part.parse().expect("the release toolchain must be numeric"))
        .collect();
    let manifest = manifest();
    let msrv: Vec<u32> = manifest["package"]["rust-version"]
        .as_str()
        .expect("package.rust-version must be a string")
        .split('.')
        .map(|part| part.parse().expect("rust-version must be numeric"))
        .collect();
    assert_eq!(
        release.len(),
        3,
        "release builds must name one exact X.Y.Z stable release, not a channel: {toolchain}"
    );
    assert!(
        release[..2] >= msrv[..],
        "the release toolchain {toolchain} must not fall below the declared MSRV"
    );

    let installs: Vec<_> = workflow_steps(&workflow)
        .filter(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("dtolnay/rust-toolchain@"))
        })
        .collect();
    assert_eq!(
        installs.len(),
        4,
        "the macOS, Windows, .deb, and .rpm builds each install the release toolchain"
    );
    for step in installs {
        assert_eq!(
            step["with"]["toolchain"].as_str(),
            Some("${{ env.RUST_RELEASE_TOOLCHAIN }}"),
            "every rustup-based release build must install the pinned toolchain"
        );
    }
    assert_eq!(
        (
            workflow["jobs"]["prepare"]["outputs"]["rust"].as_str(),
            workflow["jobs"]["android"]["with"]["rust"].as_str(),
        ),
        (
            Some("${{ env.RUST_RELEASE_TOOLCHAIN }}"),
            Some("${{ needs.prepare.outputs.rust }}"),
        ),
        "the Android build must get the pinned toolchain as well"
    );
}

#[test]
fn android_build_installs_the_toolchain_its_caller_names() {
    let android = android_workflow();
    assert_eq!(
        android["on"]["workflow_call"]["inputs"]["rust"]["type"].as_str(),
        Some("string"),
        "android.yml must take the Rust toolchain as an input"
    );
    let installs: Vec<_> = workflow_steps(&android)
        .filter(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("dtolnay/rust-toolchain@"))
        })
        .collect();
    assert_eq!(installs.len(), 1, "android.yml installs Rust once");
    assert_eq!(
        installs[0]["with"]["toolchain"].as_str(),
        Some("${{ inputs.rust }}"),
        "the Android build must install the toolchain that release.yml pins"
    );
}

#[test]
fn releases_sign_one_apk_with_every_architecture() {
    let android = android_workflow();
    let universal = &android["jobs"]["universal"];
    assert_eq!(
        universal["needs"].as_str(),
        Some("apk"),
        "the universal APK must wait for every architecture's build"
    );
    assert!(
        universal["timeout-minutes"].as_u64().is_some(),
        "a hung merge must not hold a runner for six hours"
    );
    let merge = step_named(universal, "Merge the APKs")["run"]
        .as_str()
        .unwrap_or_default();
    let architectures = android["jobs"]["apk"]["strategy"]["matrix"]["include"]
        .as_sequence()
        .expect("android.yml must build a matrix of architectures");
    for entry in architectures {
        let arch = entry["arch"]
            .as_str()
            .expect("matrix entries must name an arch");
        assert!(
            merge.contains(&format!("dist/tributary-android-{arch}-unsigned.apk")),
            "the universal APK must hold the {arch} libraries"
        );
    }
    let upload = step_named(universal, "Upload the unsigned APK");
    assert_eq!(
        upload["with"]["name"].as_str(),
        Some("tributary-android-unsigned")
    );

    let release = release_workflow();
    let download = release["jobs"]["android-sign"]["steps"]
        .as_sequence()
        .into_iter()
        .flatten()
        .find(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("actions/download-artifact@"))
        })
        .expect("the signing job must download the unsigned APK");
    assert_eq!(
        download["with"]["name"].as_str(),
        Some("tributary-android-unsigned"),
        "releases must sign the APK that holds every architecture"
    );
}

#[test]
fn android_builds_are_bounded_and_signed_with_the_build_tools_they_use() {
    let android = android_workflow();
    let apk = &android["jobs"]["apk"];
    assert!(
        apk["timeout-minutes"].as_u64().is_some(),
        "a hung Android build must not hold a runner for six hours"
    );
    let upload = step_named(apk, "Upload the unsigned APK");
    assert!(
        matches!(upload["with"]["retention-days"].as_u64(), Some(3..=14)),
        "unsigned APKs from every change must expire soon, but not before the signing job can be re-run"
    );

    let release = release_workflow();
    let sign = &release["jobs"]["android-sign"];
    let version = apk["env"]["BUILD_TOOLS"]
        .as_str()
        .expect("android.yml must pin BUILD_TOOLS");
    assert!(
        version.split('.').count() == 3
            && version.split('.').all(|part| part.parse::<u32>().is_ok()),
        "BUILD_TOOLS must name one exact version: {version}"
    );
    assert_eq!(
        sign["env"]["BUILD_TOOLS"].as_str(),
        Some(version),
        "the signing job must use the build tools the APKs are built with"
    );
    let install = step_named(apk, "Install the Android NDK")["run"]
        .as_str()
        .unwrap_or_default();
    let script = step_named(sign, "Sign and verify")["run"]
        .as_str()
        .unwrap_or_default();
    assert!(
        install.contains("\"build-tools;$BUILD_TOOLS\"")
            && script.contains("tools=\"$ANDROID_HOME/build-tools/$BUILD_TOOLS\"")
            && !script.contains("sort -V"),
        "both jobs must use the pinned build tools, not the newest on the runner"
    );
}

#[cfg(target_os = "linux")]
const ANDROID_SIGN_TEST_HARNESS: &str = r#"
test_dir="$(mktemp -d "${TMPDIR:-/var/tmp}/tributary-android-sign.XXXXXX")"
trap 'rm -rf "$test_dir"' EXIT
cd "$test_dir"
tools="$test_dir/sdk/build-tools/$BUILD_TOOLS"
mkdir -p "$tools"
: > tributary-android-unsigned.apk
printf '%s' "$STUB_VERIFY_OUTPUT" > "$test_dir/verify-output"
cat <<'EOF' > "$tools/zipalign"
#!/bin/sh
cp "$4" "$5"
EOF
cat <<EOF > "$tools/apksigner"
#!/bin/sh
if [ "\$1" = sign ]; then
  : > signed/tributary-android.apk
  exit 0
fi
cat "$test_dir/verify-output"
exit $STUB_VERIFY_EXIT
EOF
chmod +x "$tools/zipalign" "$tools/apksigner"
export ANDROID_HOME="$test_dir/sdk"
export RUNNER_TEMP="$test_dir"
export GITHUB_STEP_SUMMARY="$test_dir/summary"
status=0
bash -e -c "$1" || status=$?
if [ -e "$test_dir/release.jks" ]; then
  echo "keystore release.jks was left behind" >&2
  exit 99
fi
printf '\n---SUMMARY---\n'
cat "$GITHUB_STEP_SUMMARY" 2>/dev/null || true
exit "$status"
"#;

#[cfg(target_os = "linux")]
fn apksigner_verify_v36(digest: &str) -> String {
    format!(
        "Signer #1 certificate DN: CN=Tributary\n\
         Signer #1 certificate SHA-256 digest: {digest}\n\
         Signer #1 certificate SHA-1 digest: 00\n"
    )
}

#[cfg(target_os = "linux")]
fn apksigner_verify_v37(digest: &str) -> String {
    format!(
        "V3.0 Signer: certificate DN: CN=Tributary\n\
         V3.0 Signer: certificate SHA-256 digest: {digest}\n\
         V3.0 Signer: certificate SHA-1 digest: 00\n"
    )
}

#[cfg(target_os = "linux")]
fn run_android_signing_step(
    verify_output: &str,
    expected_digest: &str,
    verifies: bool,
) -> (Option<i32>, String, String) {
    let release = release_workflow();
    let sign = &release["jobs"]["android-sign"];
    let version = sign["env"]["BUILD_TOOLS"]
        .as_str()
        .expect("android-sign must pin BUILD_TOOLS");
    let script = step_named(sign, "Sign and verify")["run"]
        .as_str()
        .expect("Sign and verify run script");

    let output = std::process::Command::new("bash")
        .args([
            "-e",
            "-c",
            ANDROID_SIGN_TEST_HARNESS,
            "android-sign-test",
            script,
        ])
        .env("BUILD_TOOLS", version)
        .env("ANDROID_SIGNING_KEY", "a2V5")
        .env("ANDROID_KEY_ALIAS", "tributary")
        .env("ANDROID_KEYSTORE_PASSWORD", "stand-in")
        .env("ANDROID_KEY_PASSWORD", "stand-in")
        .env("ANDROID_SIGNING_CERT_SHA256", expected_digest)
        .env("STUB_VERIFY_OUTPUT", verify_output)
        .env("STUB_VERIFY_EXIT", if verifies { "0" } else { "1" })
        .output()
        .expect("run android-sign script with stub apksigner");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let summary = stdout
        .split_once("\n---SUMMARY---\n")
        .map_or_else(String::new, |(_, text)| text.to_owned());
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        summary,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn android_signing_accepts_build_tools_36_and_37() {
    let ours = "4f".repeat(32);
    let colons = std::iter::repeat_n("4F", 32).collect::<Vec<_>>().join(":");

    for (label, verify_output) in [
        ("build-tools 36", apksigner_verify_v36(&ours)),
        ("build-tools 37", apksigner_verify_v37(&ours)),
    ] {
        for (pin_label, expected_digest) in [("hex", ours.as_str()), ("colon-hex", colons.as_str())]
        {
            let (code, stderr, summary) =
                run_android_signing_step(&verify_output, expected_digest, true);
            assert_eq!(
                code,
                Some(0),
                "expected success for {label} ({pin_label}): {stderr}"
            );
            assert!(
                summary.contains("### tributary-android.apk") && summary.contains(&ours),
                "step summary must record the verified digest for {label} ({pin_label})"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn android_signing_rejects_mismatched_and_invalid_apksigner_output() {
    let ours = "4f".repeat(32);
    let other = "c6".repeat(32);

    for (label, verify_output) in [
        ("build-tools 36 wrong digest", apksigner_verify_v36(&other)),
        ("build-tools 37 wrong digest", apksigner_verify_v37(&other)),
        (
            "multiple signers (v37 + v36)",
            format!(
                "{}{}",
                apksigner_verify_v37(&ours),
                apksigner_verify_v36(&other)
            ),
        ),
        (
            "multiple signers (v37 + unknown prefix)",
            format!(
                "{}New kind: certificate SHA-256 digest: {other}\n",
                apksigner_verify_v37(&ours)
            ),
        ),
        ("unparseable output", "nothing it can read\n".to_owned()),
        ("empty output", String::new()),
    ] {
        let (code, stderr, _) = run_android_signing_step(&verify_output, &ours, true);
        assert_eq!(
            code,
            Some(1),
            "expected failure for {label}, stderr: {stderr}"
        );
    }

    let (code, _, _) = run_android_signing_step(&apksigner_verify_v37(&ours), &ours, false);
    assert_ne!(
        code,
        Some(0),
        "non-zero apksigner verify exit must fail the signing step"
    );
}

/// Every string in a YAML tree, keys included, lower-cased and without
/// whitespace: GitHub's expressions ignore case and spacing.
fn yaml_strings(value: &serde_yaml::Value, strings: &mut Vec<String>) {
    match value {
        serde_yaml::Value::String(text) => strings.push(
            text.to_ascii_lowercase()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect(),
        ),
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                yaml_strings(item, strings);
            }
        }
        serde_yaml::Value::Mapping(entries) => {
            for (key, item) in entries {
                yaml_strings(key, strings);
                yaml_strings(item, strings);
            }
        }
        serde_yaml::Value::Tagged(tagged) => yaml_strings(&tagged.value, strings),
        _ => {}
    }
}

#[test]
fn only_the_android_signing_job_sees_the_key() {
    let (workflows_dir, workflows) = repository_workflow_names();
    let mut readers = Vec::new();
    for workflow in &workflows {
        let source = std::fs::read_to_string(workflows_dir.join(workflow))
            .unwrap_or_else(|error| panic!("workflow {workflow} must be readable: {error}"));
        let mut parsed: serde_yaml::Value = serde_yaml::from_str(&source)
            .unwrap_or_else(|error| panic!("workflow {workflow} must parse: {error}"));
        let jobs = parsed
            .as_mapping_mut()
            .and_then(|top| top.remove("jobs"))
            .unwrap_or_else(|| panic!("workflow {workflow} must have jobs"));
        let jobs = jobs
            .as_mapping()
            .unwrap_or_else(|| panic!("workflow {workflow} jobs must be a mapping"));
        // What's left (`on`, `env`, ...) applies to every job.
        let everything = std::iter::once(("(workflow level)", &parsed)).chain(
            jobs.iter()
                .map(|(id, job)| (id.as_str().unwrap_or("?"), job)),
        );
        for (id, job) in everything {
            let mut strings = Vec::new();
            yaml_strings(job, &mut strings);
            for text in &strings {
                assert!(
                    !text.contains("tojson(secrets)"),
                    "{workflow} {id}: no job may dump every secret"
                );
                for (at, _) in text.match_indices("secrets[") {
                    assert!(
                        text[at + 8..].starts_with('\'') || text[at + 8..].starts_with('"'),
                        "{workflow} {id}: a secret must be named, not computed"
                    );
                }
            }
            let reads_key = strings.iter().any(|text| {
                [
                    "secrets.android_",
                    "secrets['android_",
                    "secrets[\"android_",
                ]
                .iter()
                .any(|access| text.contains(access))
            });
            if reads_key {
                readers.push(format!("{workflow} {id}"));
            }
            assert!(
                job["secrets"].is_null(),
                "{workflow} {id}: no called workflow may be handed secrets"
            );
            let environment = job["environment"]["name"]
                .as_str()
                .or_else(|| job["environment"].as_str());
            assert_eq!(
                environment == Some("android-release"),
                (workflow.as_str(), id) == ("release.yml", "android-sign"),
                "{workflow} {id}: only the signing job may use the android-release environment"
            );
        }
    }
    assert_eq!(
        readers,
        ["release.yml android-sign"],
        "only android-sign may read the Android signing secrets"
    );

    let release = release_workflow();
    let sign = &release["jobs"]["android-sign"];
    let source = serde_yaml::to_string(sign).expect("job YAML");
    assert!(
        !source.contains("actions/checkout") && !source.contains("build.sh"),
        "the job that holds the key must not run code from the repository"
    );
    let step = step_named(sign, "Sign and verify");
    let script = step["run"].as_str().unwrap_or_default();
    assert_eq!(
        step["env"]["ANDROID_SIGNING_CERT_SHA256"].as_str(),
        Some("${{ vars.ANDROID_SIGNING_CERT_SHA256 }}"),
        "the signing job must know the certificate that installed copies have"
    );
    assert!(
        script.contains("certificate SHA-256 digest") && script.contains("!= \"$expected\""),
        "the signing job must refuse an APK signed with any other certificate"
    );
}

#[test]
fn cargo_installed_tools_are_exact_locked_releases() {
    for (label, source) in [
        ("ci.yml", CI_WORKFLOW),
        ("release.yml", RELEASE_WORKFLOW),
        ("fuzz.yml", FUZZ_WORKFLOW),
        ("security-audit.yml", SECURITY_AUDIT_WORKFLOW),
        ("build-linux.sh", BUILD_LINUX),
        ("build-macos.sh", BUILD_MACOS),
        ("build-windows.ps1", BUILD_WINDOWS),
    ] {
        for line in source
            .lines()
            .filter(|line| line.contains("cargo install "))
        {
            assert!(
                line.contains(" --locked") && line.contains(" --version "),
                "{label}: `{}` must install an exact release with its own lockfile",
                line.trim()
            );
        }
    }
}

#[test]
fn daily_security_audit_runs_the_same_cargo_audit_as_ci() {
    let install = |source: &str| -> Vec<String> {
        source
            .lines()
            .filter(|line| line.contains("cargo install cargo-audit"))
            .map(|line| line.trim().to_owned())
            .collect()
    };
    let ci = install(CI_WORKFLOW);
    assert_eq!(ci.len(), 1, "ci.yml must install cargo-audit exactly once");
    assert_eq!(
        install(SECURITY_AUDIT_WORKFLOW),
        ci,
        "the daily security audit must install the cargo-audit release CI installs"
    );
    assert!(
        SECURITY_AUDIT_WORKFLOW
            .lines()
            .any(|line| line.trim() == "run: cargo audit"),
        "the daily security audit must run plain `cargo audit` with .cargo/audit.toml, like CI"
    );
}

#[test]
fn release_builds_require_the_committed_lockfile() {
    for (label, source) in [
        ("release.yml", RELEASE_WORKFLOW),
        ("build-linux.sh", BUILD_LINUX),
        ("build-macos.sh", BUILD_MACOS),
        ("build-windows.ps1", BUILD_WINDOWS),
        ("PKGBUILD", ARCH_PKGBUILD),
        ("tributary.spec", RPM_SPEC),
    ] {
        let builds: Vec<_> = source
            .lines()
            .map(|line| {
                let line = line.trim();
                line.strip_prefix("run: ").unwrap_or(line)
            })
            .filter(|command| {
                command.starts_with("cargo build") || command.starts_with("cargo deb")
            })
            .collect();
        assert!(!builds.is_empty(), "{label} must contain its release build");
        for command in builds {
            assert!(
                command.contains(" --locked"),
                "{label}: `{command}` must build against the committed Cargo.lock"
            );
        }
    }
}

#[test]
fn release_assets_are_attested_before_publication() {
    let workflow = release_workflow();
    let jobs = workflow["jobs"]
        .as_mapping()
        .expect("release jobs must be a mapping");
    let attest = &workflow["jobs"]["attest"];
    assert_eq!(
        attest["if"].as_str(),
        Some("github.event_name == 'release'")
    );
    assert_eq!(
        yaml_string_list(&workflow["jobs"]["publish"], "needs"),
        ["prepare", "checksums", "attest"],
        "assets must be attested before they are published"
    );
    let permissions = attest["permissions"]
        .as_mapping()
        .expect("the attestation job must scope its own permissions");
    assert_eq!(permissions.len(), 3);
    assert_eq!(attest["permissions"]["contents"].as_str(), Some("read"));
    assert_eq!(attest["permissions"]["id-token"].as_str(), Some("write"));
    assert_eq!(
        attest["permissions"]["attestations"].as_str(),
        Some("write")
    );
    for (id, job) in jobs {
        assert!(
            id.as_str() == Some("attest") || job["permissions"]["id-token"].is_null(),
            "only the attestation job may mint an OIDC token; {id:?} requests one"
        );
    }
    let attestations: Vec<_> = attest["steps"]
        .as_sequence()
        .expect("attestation steps")
        .iter()
        .filter(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("actions/attest-build-provenance@"))
        })
        .collect();
    assert_eq!(attestations.len(), 1);
    assert_eq!(
        attestations[0]["with"]["subject-checksums"].as_str(),
        Some("SHA256SUMS.txt"),
        "the attestation subjects must be exactly the checksummed release assets"
    );
    assert!(
        yaml_string_list(&workflow["jobs"]["checksums"], "needs").contains(&"prepare".to_owned()),
        "the checksum job's dry-run guard reads prepare outputs, so it must need prepare"
    );
}

#[test]
fn developer_coverage_commands_do_not_hide_source_areas() {
    for (platform, script) in [
        ("Linux", BUILD_LINUX),
        ("macOS", BUILD_MACOS),
        ("Windows", BUILD_WINDOWS),
    ] {
        assert!(
            script.contains("cargo install cargo-llvm-cov --version 0.8.7 --locked"),
            "{platform} must install the reviewed cargo-llvm-cov release"
        );
        assert!(
            script.contains("cargo-llvm-cov 0.8.7") && script.contains("--locked --force"),
            "{platform} must detect and replace a mismatched coverage frontend"
        );
        assert!(
            script.contains("cargo llvm-cov --all-targets --all-features --locked"),
            "{platform} coverage must include every host target and feature"
        );
        assert!(
            !script.contains("--ignore-filename-regex"),
            "{platform} coverage must not hide source areas"
        );
    }

    assert!(
        BUILD_LINUX.contains("informational coverage")
            && BUILD_LINUX.contains("active Rust toolchain")
            && !BUILD_LINUX.contains("--fail-under-lines"),
        "the ambient-toolchain Linux helper must not impersonate the pinned CI gate"
    );
    assert!(
        BUILD_WINDOWS.contains("-or $Coverage")
            && BUILD_WINDOWS.contains("rustup component add llvm-tools-preview")
            && BUILD_WINDOWS.contains("--target $RustTarget --summary-only"),
        "Windows coverage must retain its native target and matching LLVM tools"
    );
    assert!(
        README.contains("coverage-baseline.txt")
            && README.contains("does not compare it with the base branch")
            && README.contains("repository review policy treats the floor as a")
            && README.contains("ratchet: ordinary changes keep or raise it")
            && README.contains("lowering it requires a dedicated")
            && README.contains("measurement-definition change"),
        "the threshold enforcement and separate review ratchet must be documented accurately"
    );
}

/// The header bar's EQ button icon, which GNOME's icon theme lacks.
const EQUALIZER_ICON: &str = "io.github.jm2.tributary-equalizer-symbolic.svg";

/// The icon's path in the source tree, and under an install prefix.
fn equalizer_icon_paths() -> (String, String) {
    (
        format!("data/icons/hicolor/scalable/actions/{EQUALIZER_ICON}"),
        format!("icons/hicolor/scalable/actions/{EQUALIZER_ICON}"),
    )
}

#[test]
fn cargo_deb_and_rpm_assets_install_the_equalizer_icon() {
    let (source, installed) = equalizer_icon_paths();
    assert!(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(&source)
            .is_file(),
        "{source} is missing"
    );
    let manifest = manifest();
    let deb = manifest["package"]["metadata"]["deb"]["assets"]
        .as_array()
        .expect("package.metadata.deb.assets must be an array");
    assert!(
        deb.iter().any(|asset| {
            asset[0].as_str() == Some(source.as_str())
                && asset[1].as_str() == Some("usr/share/icons/hicolor/scalable/actions/")
        }),
        "the .deb does not install {source}"
    );
    let rpm = manifest["package"]["metadata"]["generate-rpm"]["assets"]
        .as_array()
        .expect("package.metadata.generate-rpm.assets must be an array");
    let destination = format!("/usr/share/{installed}");
    assert!(
        rpm.iter().any(|asset| {
            asset["source"].as_str() == Some(source.as_str())
                && asset["dest"].as_str() == Some(destination.as_str())
        }),
        "the generated .rpm does not install {source}"
    );
}

#[test]
fn distribution_packages_and_bundles_install_the_equalizer_icon() {
    let (source, installed) = equalizer_icon_paths();
    for (package, text, destination) in [
        (
            "tributary.spec",
            RPM_SPEC,
            format!("%{{buildroot}}%{{_datadir}}/{installed}"),
        ),
        (
            "PKGBUILD",
            ARCH_PKGBUILD,
            format!("$pkgdir/usr/share/{installed}"),
        ),
        (
            "Flatpak manifest",
            FLATPAK_MANIFEST,
            format!("/app/share/{installed}"),
        ),
    ] {
        assert!(
            text.contains(&source) && text.contains(&destination),
            "{package} does not install {source} to {destination}"
        );
    }
    let spec_files = RPM_SPEC
        .split("%files")
        .nth(1)
        .expect("tributary.spec has a %files section");
    assert!(
        spec_files.contains(&format!("%{{_datadir}}/{installed}")),
        "tributary.spec does not list the icon under %files"
    );

    // The Windows and macOS bundles copy the whole icon tree.
    assert!(BUILD_WINDOWS.contains(r#"$appIconsSrc = "data\icons\hicolor""#));
    assert!(BUILD_MACOS
        .contains(r#"cp -R "${APP_ICONS_SRC}/." "${RESOURCES_DIR}/share/icons/hicolor/""#));
}
