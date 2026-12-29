#!/usr/bin/env python3
# Check that normal and failsafe Dropbear disable local and remote forwarding without disabling password login.
# Usage: check-dropbear.py [ROOT [NAND_UBI]]
from pathlib import Path
import struct, subprocess, sys, zlib

HERE = Path(__file__).resolve().parent

def nand_files(raw, wanted):
    # Decode only the requested files from the image builder's UBI/UBIFS layout.
    files, entries = {}, []
    for off in range(0, len(raw), 131072):
        if raw[off:off + 4] != b'UBI#' or struct.unpack_from('>I', raw, off + 2056)[0] != 0:
            continue
        pos = off + 4096
        while pos + 24 <= min(off + 131072, len(raw)):
            magic, crc, seq, length, typ = struct.unpack_from('<IIQIB', raw, pos)
            if magic != 0x06101831:
                break
            if length < 24 or pos + length > len(raw):
                raise ValueError('invalid UBIFS node')
            node = raw[pos:pos + length]
            if typ == 1:
                inum = struct.unpack_from('<I', node, 24)[0]
                block = struct.unpack_from('<I', node, 28)[0] & 0x1fffffff
                size, comp = struct.unpack_from('<IH', node, 40)
                files.setdefault(inum, {})[block] = (node[48:], size, comp)
            elif typ == 2:
                parent = struct.unpack_from('<I', node, 24)[0]
                inum = struct.unpack_from('<Q', node, 40)[0]
                nlen = struct.unpack_from('<H', node, 50)[0]
                entries.append((parent, inum, node[56:56 + nlen].decode()))
            pos += (length + 7) & ~7
    out = {}
    for name in wanted:
        inum = 1
        for part in name.split('/'):
            inum = next(i for p, i, n in entries if p == inum and n == part)
        data = []
        for block in sorted(files[inum]):
            payload, size, comp = files[inum][block]
            if comp == 2:
                payload = zlib.decompress(payload, -11)
            elif comp != 0:
                raise ValueError('unsupported UBIFS compression')
            if len(payload) != size:
                raise ValueError('invalid UBIFS data size')
            data.append(payload)
        out[name] = b''.join(data).decode()
    return out

def run(script):
    return subprocess.run(['sh', '-c', script], text=True, capture_output=True, check=True).stdout.splitlines()

def check(label, files):
    config = files['etc/config/dropbear']
    options = [line.strip() for line in config.splitlines() if line.strip().startswith('option ')]
    for option in ("option LocalPortForward 'off'", "option RemotePortForward 'off'", "option PasswordAuth 'on'", "option RootPasswordAuth 'on'"):
        assert option in options, f'{label}: missing {option}'
    init = files['etc/init.d/dropbear']
    start = init.index('procd_set_param command "$PROG"')
    end = init.index('config_list_foreach', start)
    # Execute the actual normal-boot command construction with mocked procd functions.
    section = init[start:end]
    for value, local in (('0', '0'), ('0', '1'), ('1', '0'), ('1', '1')):
        mock = '''procd_set_param() { shift; printf '%s\n' "$@"; }
procd_append_param() { shift; printf '%s\n' "$@"; }
PROG=/usr/sbin/dropbear
pid_file=/var/run/dropbear.pid
PasswordAuth=1 RootPasswordAuth=1 RootLogin=1
iface= ipaddrs= Port=22 GatewayPorts=0 LocalPortForward=1 ForceCommand=
'''
        args = run(mock.replace('LocalPortForward=1', 'LocalPortForward=' + local) + 'RemotePortForward=' + value + chr(10) + section + chr(10) + 'true')
        for flag in ('-j', '-k'):
            assert flag in args, f'{label}: normal Dropbear lacks {flag}'
        assert not set(args) & {'-s', '-g', '-B', '-w'}, f'{label}: normal password login changed'

    failsafe = files['lib/preinit/99_10_failsafe_dropbear']
    start = failsafe.index('    # Use the same SSH login settings'.strip())
    end = failsafe.rindex('}', start)
    # Run the failsafe launch code with a mocked Dropbear executable.
    mock = '''uci() { echo on; }
dropbear() { printf '%s\n' "$@" >&3; }
kargs=
exec 3>&1
'''
    args = run(mock + 'test_failsafe() {' + chr(10) + failsafe[start:end] + chr(10) + '}' + chr(10) + 'test_failsafe')
    for flag in ('-j', '-k'):
        assert flag in args, f'{label}: failsafe Dropbear lacks {flag}'
    assert not set(args) & {'-s', '-g', '-B', '-w'}, f'{label}: failsafe password login changed'
    print(f'{label}: normal and failsafe Dropbear use -j and -k; password login remains enabled')

def main():
    if len(sys.argv) > 3:
        raise SystemExit('usage: check-dropbear.py [ROOT [NAND_UBI]]')
    root = Path(sys.argv[1]) if len(sys.argv) >= 2 else HERE / 'rootfs'
    names = ['etc/config/dropbear', 'etc/init.d/dropbear', 'lib/preinit/99_10_failsafe_dropbear']
    check('SD' if len(sys.argv) >= 2 else 'source', {n: (root / n).read_text() for n in names})
    if len(sys.argv) == 3:
        check('NAND', nand_files(Path(sys.argv[2]).read_bytes(), names))

if __name__ == '__main__':
    try:
        main()
    except (AssertionError, OSError, ValueError, KeyError, StopIteration, struct.error, subprocess.CalledProcessError) as e:
        print(f'Dropbear check failed: {e}', file=sys.stderr)
        raise SystemExit(1)
