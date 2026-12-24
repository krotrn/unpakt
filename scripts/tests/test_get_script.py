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
    def dry_run(self, os_release, *args, display=False, glibc="2.41"):
        with tempfile.NamedTemporaryFile("w", suffix="os-release") as f:
            f.write(os_release)
            f.flush()
            env = {k: v for k, v in os.environ.items() if k not in ("DISPLAY", "WAYLAND_DISPLAY")}
            env["UNPAKT_OS_RELEASE"] = f.name
            env["UNPAKT_GLIBC"] = glibc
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

    def test_other_distributions_get_the_appimage_for_the_user(self):
        commands = self.dry_run("ID=fedora\n", display=True)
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
            commands = self.dry_run("ID=fedora\n", *args, display=display)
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

    def test_unknown_option_fails(self):
        result = subprocess.run(["sh", str(GET), "--bogus"], capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Unknown option", result.stderr)


if __name__ == "__main__":
    unittest.main()
