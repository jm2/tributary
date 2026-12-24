#!/usr/bin/env python3
"""Exercise build-helper routing without compiling or launching the desktop."""

import itertools
import json
import os
import shutil
import subprocess  # nosec B404 -- checked-in scripts run against local fixtures
import sys
import textwrap
import unittest
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory


REPOSITORY = Path(__file__).resolve().parent.parent
FAKE_TOOL = r'''#!/usr/bin/env python3
import json
import os
import shutil
import sys
from pathlib import Path

tool = Path(sys.argv[0]).name
arguments = sys.argv[1:]
with Path(os.environ["HELPER_CALLS"]).open("a") as calls:
    calls.write(json.dumps([tool, str(Path.cwd()), arguments]) + "\n")
if tool == "rustc":
    print("host: " + os.environ["HELPER_HOST"])
elif tool == "brew" and arguments == ["--prefix"]:
    print(os.environ["HELPER_BREW_PREFIX"])
elif tool == "cargo" and arguments[0] == "build":
    status = int(os.environ.get("HELPER_BUILD_STATUS", "0"))
    if status:
        sys.exit(status)
    target_dir = Path(arguments[arguments.index("--target-dir") + 1]) if "--target-dir" in arguments else Path("target")
    if "--target" in arguments:
        target_dir /= arguments[arguments.index("--target") + 1]
    binary = target_dir / "release" / "tributary"
    binary.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(__file__, binary)
    binary.chmod(0o755)
elif tool == "artifact-policy":
    sys.exit(int(os.environ.get("HELPER_POLICY_STATUS", "0")))
elif tool == "tributary":
    print("fixture desktop stdout")
    print("fixture desktop stderr", file=sys.stderr)
    sys.exit(int(os.environ.get("HELPER_APP_STATUS", "0")))
'''


class BuildHelperTests(unittest.TestCase):
    """Check side-effect ordering, native artifact selection, and launch exits."""

    def setUp(self):
        """Copy the real helpers into a repository with synthetic build tools."""
        temporary = TemporaryDirectory(prefix="tributary-build-helpers-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve() / "Repository With Spaces"
        self.scripts = self.root / "scripts"
        self.scripts.mkdir(parents=True)
        for platform in ("linux", "macos"):
            name = f"build-{platform}.sh"
            shutil.copyfile(REPOSITORY / "scripts" / name, self.scripts / name)
        self.calls = self.root / "calls.jsonl"
        self.bin = self.root / "tools"
        self.bin.mkdir()
        for name in ("cargo", "rustc", "brew", "pkg-config", "readelf", "artifact-policy"):
            self.write_executable(self.bin / name, FAKE_TOOL)
        for name, tool in (
            ("validate-package-compliance.sh", "artifact-policy"),
            ("validate-package-metadata.sh", "metadata-policy"),
        ):
            path = self.root / "build-aux" / "linux" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            self.write_executable(path, f'#!/bin/sh\nexec "{self.bin / tool}" "$@"\n')
        self.write_executable(self.bin / "metadata-policy", FAKE_TOOL)
        (self.scripts / "macos-package-policy.sh").write_text(
            'macos_package_policy_load() { return 0; }\n'
            'macos_validate_macho_copy_control() {\n'
            '  MACOS_PACKAGE_POLICY_REASON="fixture policy rejection"\n'
            '  artifact-policy "$@"\n'
            '}\n'
        )
        (self.scripts / "macos-icon-bundle-policy.sh").write_text("")
        (self.root / "Cargo.toml").write_text('[package]\nversion = "0.6.2"\n')
        self.dist = self.root / "dist"
        self.dist.mkdir()
        (self.dist / "existing-package").write_text("preserve me")
        self.environment = {
            **os.environ,
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "HELPER_CALLS": str(self.calls),
            "HELPER_BREW_PREFIX": str(self.root / "Homebrew With Spaces"),
            "CARGO_TARGET_DIR": str(self.root / "unexpected-target"),
            "CARGO_BUILD_TARGET": "wasm32-unknown-unknown",
            "CDPATH": str(self.root.parent),
        }

    @staticmethod
    def write_executable(path, contents):
        """Create a local tool fixture that can be found through PATH."""
        path.write_text(contents)
        path.chmod(0o755)

    def run_helper(self, platform, *arguments, **overrides):
        """Run from outside the checkout and capture output plus tool calls."""
        self.calls.write_text("")
        host = "aarch64-apple-darwin" if platform == "macos" else "x86_64-unknown-linux-gnu"
        # Both supported platforms provide /bin/bash. Execute the checked-in
        # helper copy with separate arguments; PATH selects fixture build tools.
        result = subprocess.run(  # nosec B603 -- local fixtures, no shell expansion
            ["/bin/bash", str(self.scripts / f"build-{platform}.sh"), *arguments],
            cwd=self.root.parent,
            env={**self.environment, "HELPER_HOST": host, **overrides},
            capture_output=True,
            text=True,
            shell=False,
            timeout=20,
            check=False,
        )
        calls = [json.loads(line) for line in self.calls.read_text().splitlines()]
        return result, calls

    def test_conflicts_fail_before_tool_invocation(self):
        """Reject every run conflict and ambiguous quick mode without setup."""
        quick = ("--fmt", "--check", "--clippy", "--coverage")
        for platform in ("linux", "macos"):
            packages = ("--dmg",) if platform == "macos" else ("--flatpak", "--deb", "--rpm", "--arch-pkg")
            conflicts = [("--run", flag) for flag in (*quick, *packages)]
            conflicts += list(itertools.combinations(quick, 2))
            conflicts += list(itertools.product(quick, packages))
            for flags in conflicts:
                for arguments in (flags, flags[::-1]):
                    with self.subTest(platform=platform, arguments=arguments):
                        result, calls = self.run_helper(platform, *arguments)
                        self.assertEqual(result.returncode, 2, result.stderr)
                        self.assertEqual(calls, [])

    def test_help_and_format_need_no_desktop_tools(self):
        """Help is inert; formatting invokes only Cargo in the repository."""
        for platform in ("linux", "macos"):
            with self.subTest(platform=platform):
                result, calls = self.run_helper(platform, "--help")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--run", result.stdout)
                self.assertEqual(calls, [])
                result, calls = self.run_helper(platform, "--fmt")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(calls, [["cargo", str(self.root), ["fmt"]]])

    def test_run_builds_validates_then_launches_native_artifact(self):
        """Use the locked native build, preserve terminal output and app status."""
        for platform in ("linux", "macos"):
            with self.subTest(platform=platform):
                result, calls = self.run_helper(platform, "--run", HELPER_APP_STATUS="23")
                self.assertEqual(result.returncode, 23, result.stderr)
                self.assertIn("fixture desktop stdout", result.stdout)
                self.assertIn("fixture desktop stderr", result.stderr)
                names = [call[0] for call in calls]
                self.assertLess(names.index("cargo"), names.index("artifact-policy"))
                self.assertLess(names.index("artifact-policy"), names.index("tributary"))
                build = next(call[2] for call in calls if call[0] == "cargo")
                self.assertIn("--locked", build)
                target = build[build.index("--target") + 1]
                target_dir = build[build.index("--target-dir") + 1]
                self.assertEqual(target_dir, str(self.root / "target"))
                self.assertNotEqual(target, self.environment["CARGO_BUILD_TARGET"])
                binary = str(Path(target_dir) / target / "release" / "tributary")
                validation = next(call[2] for call in calls if call[0] == "artifact-policy")
                self.assertEqual(validation[-1], binary)
                self.assertTrue(all(call[1] == str(self.root) for call in calls))
                self.assertEqual(list(self.dist.iterdir()), [self.dist / "existing-package"])

    def test_failures_never_launch_an_existing_binary(self):
        """A failed rebuild or rejected artifact cannot launch stale output."""
        for platform in ("linux", "macos"):
            result, _ = self.run_helper(platform, "--run")
            self.assertEqual(result.returncode, 0, result.stderr)
            for failure in ("HELPER_BUILD_STATUS", "HELPER_POLICY_STATUS"):
                with self.subTest(platform=platform, failure=failure):
                    result, calls = self.run_helper(platform, "--run", **{failure: "17"})
                    self.assertNotEqual(result.returncode, 0)
                    self.assertNotIn("tributary", [call[0] for call in calls])

    def test_foreign_toolchain_is_rejected_before_build(self):
        """Refuse to execute an artifact built for an incompatible platform."""
        for platform in ("linux", "macos"):
            result, calls = self.run_helper(platform, "--run", HELPER_HOST="wasm32-unknown-unknown")
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual([call[0] for call in calls], ["rustc"])

    def test_linux_default_build_does_not_launch(self):
        """Validate the default release artifact without launching it."""
        result, calls = self.run_helper("linux")
        self.assertEqual(result.returncode, 0, result.stderr)
        validation = [call[2] for call in calls if call[0] == "artifact-policy"]
        self.assertEqual(validation, [["--elf", str(self.root / "target/release/tributary")]])
        self.assertNotIn("tributary", [call[0] for call in calls])


class MergeApksTests(unittest.TestCase):
    """Check that one APK for every architecture keeps each one's libraries."""

    def setUp(self):
        """Make a scratch directory for fixture APKs."""
        temporary = TemporaryDirectory(prefix="tributary-merge-apks-")
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)

    def apk(self, name, abi, files=None, afpr=b"random"):
        """Write a fixture APK with shared files and one architecture's library."""
        path = self.directory / name
        with zipfile.ZipFile(path, "w") as apk:
            apk.writestr("AndroidManifest.xml", b"manifest")
            apk.writestr("resources.arsc", b"resources", zipfile.ZIP_STORED)
            apk.writestr("assets/afpr", afpr)
            for file, content in (files or {}).items():
                apk.writestr(file, content)
            apk.writestr(f"lib/{abi}/libtributary.so", abi.encode(), zipfile.ZIP_DEFLATED)
        return path

    def merge(self, *inputs):
        """Run the merge script and return its result and output path."""
        output = self.directory / "merged.apk"
        result = subprocess.run(  # nosec B603 -- the checked-in helper on local fixtures
            [sys.executable, "-I", REPOSITORY / "build-aux/android/merge-apks.py", output, *inputs],
            capture_output=True,
            text=True,
            check=False,
        )
        return result, output

    def test_libraries_of_both_architectures_are_kept(self):
        """The merged APK holds the shared files once and every library."""
        result, output = self.merge(
            self.apk("arm64.apk", "arm64-v8a"), self.apk("x64.apk", "x86_64", afpr=b"other")
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        with zipfile.ZipFile(output) as merged:
            self.assertEqual(
                sorted(merged.namelist()),
                [
                    "AndroidManifest.xml",
                    "assets/afpr",
                    "lib/arm64-v8a/libtributary.so",
                    "lib/x86_64/libtributary.so",
                    "resources.arsc",
                ],
            )
            self.assertEqual(merged.read("lib/x86_64/libtributary.so"), b"x86_64")
            # Android maps resources.arsc straight from the APK.
            self.assertEqual(merged.getinfo("resources.arsc").compress_type, zipfile.ZIP_STORED)

    def test_different_shared_files_are_refused(self):
        """APKs built from different sources can't be merged."""
        for files in ({"classes.dex": b"other"}, {"assets/extra": b"extra"}):
            with self.subTest(files=files):
                result, output = self.merge(
                    self.apk("arm64.apk", "arm64-v8a", {"classes.dex": b"dex"}),
                    self.apk("x64.apk", "x86_64", {"classes.dex": b"dex", **files}),
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(output.exists())

    def test_one_architecture_twice_is_refused(self):
        """Two builds of the same architecture would collide."""
        arm64 = self.apk("arm64.apk", "arm64-v8a")
        result, output = self.merge(arm64, arm64)
        self.assertIn("repeats the architecture arm64-v8a", result.stderr)
        self.assertFalse(output.exists())


def run_step_script(text, name):
    """Return the shell script of the workflow step called NAME, dedented."""
    lines = text.splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == f"- name: {name}")
    run = next(i for i in range(start, len(lines)) if lines[i].strip() == "run: |")
    indent = len(lines[run]) - len(lines[run].lstrip())
    script = []
    for line in lines[run + 1 :]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        script.append(line)
    return textwrap.dedent("\n".join(script))


class AndroidSigningTests(unittest.TestCase):
    """Exercise release.yml's 'Sign and verify' step with stand-in SDK tools."""

    OURS = "4f" * 32
    OTHER = "c6" * 32
    # Formats `apksigner verify --print-certs` writes in build-tools 36 and 37.
    OLD = (
        "Signer #1 certificate DN: CN=Tributary\n"
        "Signer #1 certificate SHA-256 digest: {}\n"
        "Signer #1 certificate SHA-1 digest: 00\n"
    )
    NEW = (
        "V3.0 Signer: certificate DN: CN=Tributary\n"
        "V3.0 Signer: certificate SHA-256 digest: {}\n"
        "V3.0 Signer: certificate SHA-1 digest: 00\n"
    )

    def sign(self, certs, pin=OURS, verifies=True):
        """Run the release signing step with a stub apksigner printing CERTS."""
        with TemporaryDirectory(prefix="tributary-android-sign-") as scratch:
            tmp = Path(scratch)
            runner_temp = tmp / "runner-temp"
            runner_temp.mkdir()
            tools = tmp / "sdk/build-tools/37.0.0"
            tools.mkdir(parents=True)
            (tmp / "tributary-android-unsigned.apk").write_bytes(b"apk")
            (runner_temp / "certs").write_text(certs)
            zipalign = tools / "zipalign"
            zipalign.write_text('#!/bin/sh\ncp "$4" "$5"\n')
            zipalign.chmod(0o755)
            apksigner = tools / "apksigner"
            apksigner.write_text(
                '#!/bin/sh\n'
                'if [ "$1" = sign ]; then\n'
                '  : > "$RUNNER_TEMP/signed"\n'
                '  : > signed/tributary-android.apk\n'
                '  exit 0\n'
                'fi\n'
                f'cat "$RUNNER_TEMP/certs"; exit {0 if verifies else 1}\n'
            )
            apksigner.chmod(0o755)
            workflow = (REPOSITORY / ".github/workflows/release.yml").read_text()
            (runner_temp / "sign.sh").write_text(run_step_script(workflow, "Sign and verify"))
            stand_in = tmp.name
            env = {
                "PATH": os.environ["PATH"],
                "ANDROID_HOME": str(tmp / "sdk"),
                "BUILD_TOOLS": "37.0.0",
                "RUNNER_TEMP": str(runner_temp),
                "ANDROID_SIGNING_KEY": "a2V5",
                "ANDROID_KEY_ALIAS": "tributary",
                "ANDROID_KEYSTORE_PASSWORD": stand_in,
                "ANDROID_KEY_PASSWORD": stand_in,
                "ANDROID_SIGNING_CERT_SHA256": pin,
            }
            done = subprocess.run(  # nosec B603 -- checked-in workflow step on local fixtures
                ["/bin/bash", "runner-temp/sign.sh"],
                cwd=tmp,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertFalse(
                (runner_temp / "release.jks").exists(), "temporary keystore was left behind"
            )
            return done, (runner_temp / "signed").exists()

    def test_release_accepts_36_and_37_output_for_pinned_certificate(self):
        """Both apksigner 36 and 37 outputs pass when matching the pinned SHA-256."""
        colons = ":".join(["4F"] * 32)
        for form in (self.OLD, self.NEW):
            for pin in (self.OURS, colons):
                with self.subTest(form=form.splitlines()[1], pin=pin[:8]):
                    done, signed = self.sign(form.format(self.OURS), pin=pin)
                    self.assertEqual((done.returncode, signed), (0, True), done.stderr)
            done, _ = self.sign(form.format(self.OTHER))
            self.assertEqual(done.returncode, 1)
            self.assertIn("is signed by certificate", done.stderr)

    def test_release_refuses_multiple_unreadable_or_unverified_certificates(self):
        """Fail closed on extra signers, unparseable/empty output, or verify error."""
        cases = (
            self.NEW.format(self.OURS) + self.OLD.format(self.OTHER),
            self.NEW.format(self.OURS) + f"New kind: certificate SHA-256 digest: {self.OTHER}\n",
            "nothing it can read\n",
            "",
        )
        for certs in cases:
            with self.subTest(certs=certs[:40]):
                done, _ = self.sign(certs)
                self.assertEqual(done.returncode, 1, done.stdout)
        done, _ = self.sign(self.NEW.format(self.OURS), verifies=False)
        self.assertNotEqual(done.returncode, 0)


if __name__ == "__main__":
    unittest.main()
