"""get.sh, the one-command installer: which route it takes on each system."""

import hashlib
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

GET = Path(__file__).resolve().parents[2] / "get.sh"


@unittest.skipUnless(shutil.which("sh"), "needs a POSIX shell")
class GetScriptTests(unittest.TestCase):
    def dry_run(self, os_release, *args, display=False, glibc="2.41", machine="x86_64"):
        with tempfile.NamedTemporaryFile("w", suffix="os-release") as f:
            f.write(os_release)
            f.flush()
            env = {k: v for k, v in os.environ.items() if k not in ("DISPLAY", "WAYLAND_DISPLAY")}
            env["UNPAKT_OS_RELEASE"] = f.name
            env["UNPAKT_GLIBC"] = glibc
            env["UNPAKT_MACHINE"] = machine
            env["HOME"] = "/home/u"
            env.pop("XDG_DATA_HOME", None)
            env.pop("XDG_CONFIG_HOME", None)
            if display:
                env["WAYLAND_DISPLAY"] = "wayland-0"
            result = subprocess.run(
                ["sh", str(GET), "--dry-run", *args], env=env, capture_output=True, text=True, check=False
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        return [line[2:] for line in result.stdout.splitlines() if line.startswith("+ ")]

    def test_arch_uses_the_pacman_repository(self):
        commands = self.dry_run("ID=endeavouros\nID_LIKE=arch\n", display=True)
        self.assertEqual(commands[-1], "sudo pacman -Sy --needed --noconfirm unpakt")

    def test_debian_and_ubuntu_derivatives_use_the_release_deb(self):
        for os_release in ("ID=debian\n", 'ID=linuxmint\nID_LIKE="ubuntu debian"\n'):
            commands = self.dry_run(os_release, display=True)
            self.assertIn("download and verify unpakt_VERSION-1_amd64.deb", commands)
            self.assertEqual(commands[-1], "sudo apt-get install -y /unpakt_VERSION-1_amd64.deb")

    def test_fedora_and_opensuse_use_the_release_rpm(self):
        for os_release, install in (
            ("ID=fedora\n", "dnf install -y"),
            ('ID=opensuse-tumbleweed\nID_LIKE="opensuse suse"\n', "zypper --non-interactive install --allow-unsigned-rpm"),
        ):
            with self.subTest(os_release):
                commands = self.dry_run(os_release, display=True)
                self.assertEqual(
                    commands,
                    [
                        "download and verify unpakt-VERSION-1.x86_64.rpm",
                        f"sudo {install} /unpakt-VERSION-1.x86_64.rpm",
                    ],
                )

    def test_arm64_gets_the_files_for_arm64(self):
        for os_release, display, files in (
            ("ID=debian\n", True, ["unpakt_VERSION-1_arm64.deb"]),
            ("ID=fedora\n", True, ["unpakt-VERSION-1.aarch64.rpm"]),
            ("ID=void\n", True, ["unpakt-VERSION-aarch64.AppImage"]),
            # The pacman repository has packages for x86_64 only, like Arch itself.
            ("ID=archarm\nID_LIKE=arch\n", True, ["unpakt-VERSION-aarch64.AppImage"]),
            ("ID=debian\n", False, ["unpakt-VERSION-aarch64-linux-musl"]),
        ):
            with self.subTest(os_release, display=display):
                commands = self.dry_run(os_release, display=display, machine="aarch64")
                downloads = [c.split()[-1] for c in commands if c.startswith("download and verify")]
                self.assertEqual(downloads, files)
                self.assertNotIn("x86_64", " ".join(commands))
                self.assertNotIn("pacman", " ".join(commands))

    def test_other_processors_are_refused(self):
        result = subprocess.run(
            ["sh", str(GET)], env={**os.environ, "UNPAKT_MACHINE": "riscv64"}, capture_output=True, text=True, check=False
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("x86_64 and aarch64", result.stderr)

    def test_other_distributions_get_the_appimage_for_the_user(self):
        commands = self.dry_run("ID=void\n", display=True)
        self.assertIn("download and verify unpakt-VERSION-x86_64.AppImage", commands)
        self.assertIn("ln -sf /home/u/.local/lib/unpakt/unpakt.AppImage /home/u/.local/bin/unpakt", commands)
        self.assertIn("write /home/u/.local/share/applications/io.github.krotrn.Unpakt.desktop", commands)
        self.assertFalse(any(c.startswith("sudo") for c in commands))

    def test_without_a_session_only_the_command_line(self):
        commands = self.dry_run("ID=arch\n")
        self.assertIn("download and verify unpakt-VERSION-x86_64-linux-musl", commands)
        self.assertIn("install -m 755 /unpakt-VERSION-x86_64-linux-musl /home/u/.local/bin/unpakt", commands)
        self.assertFalse(any(c.startswith("sudo") for c in commands))

    def test_appimage_and_cli_routes_write_completions_for_the_user(self):
        for args, display in (((), False), (("--gui",), True)):
            commands = self.dry_run("ID=void\n", *args, display=display)
            self.assertIn("write /home/u/.local/share/bash-completion/completions/unpakt", commands)
            self.assertIn("write /home/u/.config/fish/completions/unpakt.fish", commands)
        # The packages ship their own.
        self.assertNotIn("completions", " ".join(self.dry_run("ID=arch\n", display=True)))

    def test_gui_flags_override_the_session(self):
        self.assertIn("sudo pacman -Sy --needed --noconfirm unpakt", self.dry_run("ID=arch\n", "--gui"))
        cli = self.dry_run("ID=arch\n", "--cli-only", display=True)
        self.assertNotIn("pacman", " ".join(cli))
        self.assertIn("download and verify unpakt-VERSION-x86_64-linux-musl", cli)

    def test_old_glibc_falls_back_to_the_command_line(self):
        commands = self.dry_run("ID=debian\n", display=True, glibc="2.36")
        self.assertNotIn("apt-get", " ".join(commands))
        self.assertIn("download and verify unpakt-VERSION-x86_64-linux-musl", commands)

    def test_source_installs_build_dependencies_then_runs_install_sh(self):
        commands = self.dry_run("ID=fedora\n", "--source", display=True)
        self.assertIn("sudo dnf install -y gcc pkgconf-pkg-config gtk4-devel libadwaita-devel", commands)
        self.assertEqual(commands[-1], "bash unpakt-VERSION/install.sh")

    def test_source_without_the_desktop_app_skips_gtk(self):
        commands = self.dry_run("ID=ubuntu\n", "--source", "--cli-only")
        self.assertIn("sudo apt-get install -y build-essential pkg-config curl ca-certificates", commands)
        self.assertNotIn("libgtk-4-dev", " ".join(commands))
        self.assertEqual(commands[-1], "bash unpakt-VERSION/install.sh --cli-only")

    def run_without_sudo(self, os_release, *args, packaged=False):
        """Really run get.sh as a user without sudo or doas, against a stub release."""
        asset = "unpakt-9.9.9-x86_64-linux-musl"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tools, home, release = root / "tools", root / "home", root / "release"
            for d in (tools, home, release):
                d.mkdir()
            for tool in (
                "awk cat chmod cp dirname grep head install mkdir mktemp mv rm sh sha256sum sort".split()
            ):
                (tools / tool).symlink_to(shutil.which(tool))
            stubs = {
                "id": "echo 1000",
                "uname": 'case $1 in -s) echo Linux ;; *) echo x86_64 ;; esac',
                "curl": f'cp "{release}/${{2##*/}}" "$4"',  # curl -fsSL <url> -o <file>
                "cargo": "exit 0",
                "pacman": f"exit {0 if packaged else 1}",
                "dpkg-query": "echo installed" if packaged else "echo config-files",
            }
            for name, body in stubs.items():
                (tools / name).write_text(f"#!/bin/sh\n{body}\n")
                (tools / name).chmod(0o755)
            (release / asset).write_text("#!/bin/sh\necho unpakt 9.9.9\n")
            digest = hashlib.sha256((release / asset).read_bytes()).hexdigest()
            (release / "SHA256SUMS").write_text(f"{digest}  {asset}\n")
            (root / "os-release").write_text(os_release)
            env = {
                "PATH": str(tools),
                "HOME": str(home),
                "WAYLAND_DISPLAY": "wayland-0",
                "UNPAKT_OS_RELEASE": str(root / "os-release"),
                "UNPAKT_GLIBC": "2.41",
            }
            result = subprocess.run(
                [str(tools / "sh"), str(GET), *args], env=env, capture_output=True, text=True, check=False
            )
            return result, os.access(home / ".local/bin/unpakt", os.X_OK)

    def test_without_sudo_the_command_line_is_installed_for_the_user(self):
        for os_release in ("ID=arch\n", "ID=debian\n"):
            with self.subTest(os_release):
                result, installed = self.run_without_sudo(os_release)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertTrue(installed, result.stdout + result.stderr)
                self.assertIn("needs root", result.stdout)
                self.assertIn("installing the command line instead", result.stdout)

    def test_without_sudo_a_packaged_unpakt_gets_no_second_copy(self):
        for os_release in ("ID=arch\n", "ID=debian\n"):
            with self.subTest(os_release):
                result, installed = self.run_without_sudo(os_release, packaged=True)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("installed system-wide", result.stderr)
                self.assertFalse(installed)

    def test_building_from_source_without_sudo_still_stops(self):
        for os_release in ("ID=debian\n", "ID=fedora\n"):
            with self.subTest(os_release):
                result, installed = self.run_without_sudo(os_release, "--source")
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("install sudo", result.stderr)
                self.assertFalse(installed)

    def run_on_fedora(self, *, has_rpm=True, sudo=True, dnf_works=True, packaged=False, existing=None):
        """Really run get.sh on a stub Fedora: the result, what dnf was told, and the user's own copy."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tools, home, release = root / "tools", root / "home", root / "release"
            for d in (tools, home / ".local/bin", release):
                d.mkdir(parents=True)
            for tool in (
                "awk cat chmod cp dirname grep head install ln mkdir mktemp mv rm sh sha256sum sort".split()
            ):
                (tools / tool).symlink_to(shutil.which(tool))
            log = root / "dnf.log"
            stubs = {
                "id": "echo 1000",
                "uname": "case $1 in -s) echo Linux ;; *) echo x86_64 ;; esac",
                "curl": f'cp "{release}/${{2##*/}}" "$4"',  # curl -fsSL <url> -o <file>
                "rpm": f"exit {0 if packaged else 1}",
                "dnf": f'echo "$1 $2 ${{3##*/}}" >> "{log}"; exit {0 if dnf_works else 1}',
            }
            if sudo:
                stubs["sudo"] = 'exec "$@"'
            for name, body in stubs.items():
                (tools / name).write_text(f"#!/bin/sh\n{body}\n")
                (tools / name).chmod(0o755)
            assets = ["unpakt-9.9.9-x86_64-linux-musl", "unpakt-9.9.9-x86_64.AppImage"]
            if has_rpm:
                assets.append("unpakt-9.9.9-1.x86_64.rpm")
            sums = ""
            for asset in assets:
                (release / asset).write_text(f"#!/bin/sh\necho {asset}\n")
                sums += f"{hashlib.sha256((release / asset).read_bytes()).hexdigest()}  {asset}\n"
            (release / "SHA256SUMS").write_text(sums)
            (root / "os-release").write_text("ID=fedora\n")
            command = home / ".local/bin/unpakt"
            if existing == "binary":
                command.write_text("old")
            elif existing == "appimage":
                image = home / ".local/lib/unpakt/unpakt.AppImage"
                image.parent.mkdir(parents=True)
                image.write_text("old")
                command.symlink_to(image)
            env = {
                "PATH": str(tools),
                "HOME": str(home),
                "WAYLAND_DISPLAY": "wayland-0",
                "UNPAKT_OS_RELEASE": str(root / "os-release"),
                "UNPAKT_GLIBC": "2.41",
            }
            result = subprocess.run(
                [str(tools / "sh"), str(GET)], env=env, capture_output=True, text=True, check=False
            )
            own = command.read_text().split()[-1] if command.exists() else None
            return result, log.read_text().splitlines() if log.exists() else [], own

    RPM = "install -y unpakt-9.9.9-1.x86_64.rpm"
    APPIMAGE = "unpakt-9.9.9-x86_64.AppImage"

    def test_the_rpm_is_installed_without_a_second_copy(self):
        for packaged in (False, True):
            with self.subTest(packaged=packaged):
                result, dnf, own = self.run_on_fedora(packaged=packaged)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((dnf, own), ([self.RPM], None))

    def test_without_a_usable_rpm_the_appimage_is_installed(self):
        for case, tried in (
            ({"has_rpm": False}, []),
            ({"sudo": False}, []),
            ({"dnf_works": False}, [self.RPM]),
        ):
            with self.subTest(case):
                result, dnf, own = self.run_on_fedora(**case)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((dnf, own), (tried, self.APPIMAGE))
                self.assertIn("Could not install the .rpm; installing the AppImage instead", result.stdout)

    def test_a_copy_of_the_user_is_updated_instead_of_adding_the_rpm(self):
        for existing in ("appimage", "binary"):
            with self.subTest(existing):
                result, dnf, own = self.run_on_fedora(existing=existing)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((dnf, own), ([], self.APPIMAGE))

    def test_an_installed_rpm_that_cannot_be_updated_gets_no_second_copy(self):
        for case in ({"has_rpm": False}, {"sudo": False}, {"dnf_works": False}):
            with self.subTest(case):
                result, _, own = self.run_on_fedora(packaged=True, **case)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("already installed", result.stderr)
                self.assertIsNone(own)

    def test_unknown_option_fails(self):
        result = subprocess.run(["sh", str(GET), "--bogus"], capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Unknown option", result.stderr)


if __name__ == "__main__":
    unittest.main()
