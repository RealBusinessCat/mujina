# Release analysis tools

These offline tools triage vulnerabilities and complete the software bill of
materials for the 2026-12-29 release. They do not build or modify disk images.

Copy this directory to a directory named `tools` inside the release folder,
beside `bom.json` and `linux-6.18.67.config`. The scripts use the parent of
`tools` as the release folder. Creating and synchronizing the SBOM also
requires the release's `publish/` directory.

```sh
python3 tools/triage-kernel.py
python3 tools/write-cve-triage.py
python3 tools/complete-sbom.py --image-root IMAGE_ROOT --packages OPENWRT_BIN
python3 tools/validate-sbom.py
```

See the comments at the beginning of each script for its inputs.
`validate-sbom.py` requires `cyclonedx-python-lib`.
