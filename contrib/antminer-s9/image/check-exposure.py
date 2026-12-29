#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Check an extracted image root for software or startup commands that open
# router ports, create outbound tunnels, or connect to remote-access services.
# Usage: check-exposure.py ROOT [SQUASHFS] [BOOT SETTINGS]
import os, re, subprocess, sys
from pathlib import Path

# Fragments specific enough to match names such as miniupnpd and luci-app-upnp.
FRAGMENTS = re.compile(
    r"upnp|natpmp|nat-pmp|libnatpmp|miniupnpc|pcp-client|autossh|tailscale|zerotier|"
    r"ngrok|wireguard|cloudflared|openvpn|openconnect|softether|easytiers?|"
    r"netbird|headscale|nebula|stunnel|frpc|frps|chisel|inlets|localtunnel|"
    r"cloudflared|remoteit|teamviewer|anydesk|rustdesk|balena|mender|"
    r"aws-iot|azure-iot|ddns|inadyn|peertopeer|bore-cli|rathole|gost|"
    r"udhcpc-upnp|transmission-remote|teleport|meshagent|tinc|zeroconf-relay",
    re.I)
# Short names are matched as whole components, such as S50frp or wg0.
TOKENS = {"frp", "wg", "tor", "n2n", "i2p", "sshuttle", "bore", "pagekite",
          "zrok", "ngrokc", "socat", "telnetd", "xray", "v2ray", "sshd-relay"}

REVERSE = re.compile(
    r"(?:\b(?:ssh|dbclient|autossh)\b[^\n]*?\s-[A-Za-z]*R\b|"
    r"\bRemoteForward\b|\bRemoteForward\s*=)", re.I)
CONTENT = re.compile(
    FRAGMENTS.pattern + r"|(?<![\w-])(?:frp|wg|wg-quick|tor|n2n|sshuttle|rathole)(?![\w-])",
    re.I)

def forbidden_name(path):
    name = path.rsplit("/", 1)[-1].lower()
    if FRAGMENTS.search(name):
        return True
    # OpenWrt run-level links prefix service names with S/K and two digits.
    name = re.sub(r"^[sk][0-9]{2}", "", name)
    parts = re.split(r"[^a-z0-9]+", name)
    return any(t in TOKENS or re.fullmatch(r"wg[0-9]+", t) for t in parts)

def scan_text(label, data, problems):
    if b"\x00" in data:
        return
    text = data.decode("utf-8", errors="replace").replace("\\\n", " ")
    for n, line in enumerate(text.splitlines(), 1):
        if line.lstrip().startswith("#"):
            continue
        if CONTENT.search(line) or REVERSE.search(line):
            problems.append(f"{label}:{n}: {line.strip()[:160]}")

def check(root, listing=(), extra=()):
    root = Path(root)
    problems = []

    def check_name(rel, target=None):
        if forbidden_name(rel) or (target and forbidden_name(target)):
            problems.append(f"/{rel}: port-mapping, tunnel or remote-access component")

    # The SquashFS listing covers /bin, /sbin, /root and every other top-level path.
    for rel, target in listing:
        check_name(rel, target)

    def fail(error):
        problems.append(f"cannot read image content: {error}")

    for base, dirs, files in os.walk(root, onerror=fail):
        for name in dirs + files:
            p = Path(base) / name
            rel = p.relative_to(root).as_posix()
            target = os.readlink(p) if p.is_symlink() else None
            check_name(rel, target)
            if p.is_symlink() or not p.is_file():
                continue
            # Read configuration and executable scripts; skip license and CA text.
            if rel in ("lib/apk/db/installed", "usr/lib/opkg/status", "etc/opkg/status"):
                for line in p.read_text(errors="replace").splitlines():
                    if line.startswith("P:"):
                        pkg = line[2:].strip()
                    elif line.startswith("Package:"):
                        pkg = line.split(":", 1)[1].strip()
                    else:
                        continue
                    if forbidden_name(pkg):
                        problems.append(f"/{rel}: installed package {pkg}")
                continue
            if rel.startswith(("etc/ssl/", "usr/share/licenses/")) or rel == "etc/services":
                continue
            with p.open("rb") as f:
                data = f.read(2 * 1024 * 1024)
            if rel.startswith(("etc/", "lib/preinit/", "lib/functions/", "lib/netifd/",
                               "usr/libexec/", "usr/lib/profile.d/", "boot/")) or data.startswith(b"#!"):
                # The SD README and warning docs are prose, but still check them.
                scan_text("/" + rel, data, problems)

    for path in extra:
        scan_text(str(Path(path).name), Path(path).read_bytes(), problems)

    if not (root / "etc").is_dir():
        problems.append("extracted root filesystem is missing /etc")
    if not any((root / db).is_file() for db in ("lib/apk/db/installed", "usr/lib/opkg/status", "etc/opkg/status")):
        problems.append("installed package database is missing")
    return sorted(set(problems))

def squashfs_listing(image):
    out = subprocess.check_output(["unsquashfs", "-lln", str(image)], text=True,
                                  stderr=subprocess.PIPE, env=dict(os.environ, LC_ALL="C"))
    entries = []
    for line in out.splitlines():
        marker = line.find("squashfs-root/")
        if marker < 0:
            continue
        item = line[marker + len("squashfs-root/"):]
        rel, sep, target = item.partition(" -> ")
        entries.append((rel, target if sep else None))
    if not entries:
        raise ValueError("SquashFS listing is empty")
    return entries

def main():
    if not 2 <= len(sys.argv) <= 4:
        raise SystemExit("usage: check-exposure.py ROOT [SQUASHFS] [BOOT SETTINGS]")
    try:
        listing = squashfs_listing(sys.argv[2]) if len(sys.argv) >= 3 else ()
        problems = check(sys.argv[1], listing, sys.argv[3:])
    except (OSError, ValueError, subprocess.SubprocessError) as e:
        print(f"exposure check failed: {e}")
        return 1
    for problem in problems:
        print("  " + problem)
    return 1 if problems else 0

if __name__ == "__main__":
    sys.exit(main())
