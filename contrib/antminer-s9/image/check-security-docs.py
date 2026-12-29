#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.

# Check the exact security warning and instructions in every S9 README.
# Usage: check-security-docs.py [--mujina REPOSITORY] [--boot FILE]
import argparse, re, sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
C = chr(96)
TEMPLATE = (
 'SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, '
 'and its web UI and API listen on your whole local network (port 80) with no login. '
 'Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. '
 'Use it only on a network you trust, never expose it to the internet, change the root password right away with '
 + C + 'passwd' + C + ', and see [section] to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.'
)
DOC_SECTION = "[Make the web UI local-only](#make-the-web-ui-local-only)"
PLAIN_SECTION = 'the section "Make the web UI local-only"'
MOTD_SECTION = 'the /boot/README.txt section "Make the web UI local-only"'
MOTD = TEMPLATE.replace("[section]", MOTD_SECTION)

RECIPE_DOCS = [
 "README.md", "contrib/antminer-s9/README.md", "contrib/antminer-s9/image/README.md",
 "contrib/antminer-s9/u-boot/README.md", "docs/antminer-s9.md",
 "docs/antminer-s9-overview.md", "RELEASE-NOTES.md",
]
MUJINA_DOCS = [
 "README.md", "docs/antminer-s9.md", "docs/antminer-s9-overview.md",
 "docs/antminer-s9-results.md", "contrib/antminer-s9/README.md",
 "contrib/antminer-s9/u-boot/README.md", "SUPPORTED_HARDWARE.md",
]

def check_text(path):
 path = Path(path)
 text = path.read_text(encoding="utf-8")
 plain = path.name == "README.txt"
 first_access = path.name == "BUILD.md"
 if plain:
  expected = TEMPLATE.replace("[section]", PLAIN_SECTION)
  heading = "SECURITY"
  local = "Make the web UI local-only"
 elif first_access:
  expected = TEMPLATE.replace("[section]", DOC_SECTION)
  heading = "## First access"
  local = "### Make the web UI local-only"
 else:
  expected = TEMPLATE.replace("[section]", DOC_SECTION)
  heading = "## Security"
  local = "### Make the web UI local-only"

 lines = text.splitlines()
 errors = []
 if heading not in lines:
  return [f"{path}: missing {heading}"]
 start = lines.index(heading)
 if start > 8:
  errors.append(f"{path}: security section is not near the top")
 end = len(lines)
 if not plain:
  for i in range(start + 1, len(lines)):
   if lines[i].startswith("## "):
    end = i
    break
 section = "\n".join(lines[start:end])
 warnings = [line for line in lines if "SECURITY WARNING:" in line]
 shown = [line[2:-2] if line.startswith("**") and line.endswith("**") else line for line in warnings]
 if shown != [expected] or expected not in section:
  errors.append(f"{path}: security warning differs from the required text")
 if local not in lines[start:end]:
  errors.append(f"{path}: referenced section does not exist in the security section")
 else:
  local_at = lines.index(local, start, end)
  warning_at = next((i for i in range(start, end) if "SECURITY WARNING:" in lines[i]), end)
  between = "\n".join(lines[warning_at + 1:local_at])
  if C + "passwd" + C not in between and not (plain and "run passwd" in between):
   errors.append(f"{path}: password instructions must follow the warning")
  local_end = local_at + 1
  while local_end < end and not lines[local_end].startswith(("### ", "## ")):
   local_end += 1
  instructions = "\n".join(lines[local_at:local_end])
  for item in ("/boot/mujina.env", "MUJINA_API_LISTEN=127.0.0.1:80",
               "MUJINA_API_LISTEN=0.0.0.0:80", "/etc/init.d/mujina-minerd restart"):
   if item not in instructions:
    errors.append(f"{path}: local-only instructions missing {item}")
 if "[section]" in text or "The API binds to localhost (127.0.0.1) by default" in text:
  errors.append(f"{path}: unresolved or outdated warning text")
 return errors

def check_motd(output, readme):
 text = Path(readme).read_text(encoding="utf-8")
 errors = []
 if output != MOTD + "\n":
  errors.append("login warning differs from the required text")
 if MOTD_SECTION not in output or "\nMake the web UI local-only\n" not in text:
  errors.append("login warning does not refer to an existing image README section")
 return errors

def main():
 ap = argparse.ArgumentParser(description=__doc__)
 ap.add_argument("--mujina", type=Path, help="also check the mujina documentation checkout")
 ap.add_argument("--boot", type=Path, help="also check this README extracted from an image")
 a = ap.parse_args()
 paths = [REPO / p for p in RECIPE_DOCS + ["BUILD.md", "contrib/antminer-s9/image/boot/README.txt"]]
 if a.mujina:
  paths += [a.mujina / p for p in MUJINA_DOCS]
 if a.boot:
  paths.append(a.boot)
 errors = []
 for path in paths:
  try:
   errors += check_text(path)
  except OSError as e:
   errors.append(str(e))
 for error in errors:
  print(error, file=sys.stderr)
 if errors:
  return 1
 print(f"security documentation: {len(paths)} files passed")
 return 0

if __name__ == "__main__":
 sys.exit(main())
