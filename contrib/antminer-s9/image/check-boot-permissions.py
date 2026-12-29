#!/usr/bin/env python3
# Check boot permissions and credential redaction using the image's own scripts.
# Usage: check-boot-permissions.py [ROOT [NAND_UBI]]
from pathlib import Path
import runpy, struct, subprocess, sys, tempfile

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
NAMES = [
    'lib/functions/mujina.sh',
    'etc/init.d/mujina-minerd',
    'etc/init.d/mujina-bootlog',
]

def run(script, input=None):
    return subprocess.run(['sh', '-c', script], input=input, text=True,
                          capture_output=True, check=True).stdout

def nand_env_mode(raw):
    # Read the UBIFS inode mode of /boot/mujina.env from the primary UBI layout.
    entries, inodes = {}, {}
    for off in range(0, len(raw), 131072):
        if raw[off:off + 4] != b'UBI#' or struct.unpack_from('>I', raw, off + 2056)[0] != 0:
            continue
        pos = off + 4096
        while pos + 24 <= min(off + 131072, len(raw)):
            magic, _, _, length, typ = struct.unpack_from('<IIQIB', raw, pos)
            if magic != 0x06101831:
                break
            if length < 24 or pos + length > len(raw):
                raise ValueError('invalid UBIFS node')
            node = raw[pos:pos + length]
            if typ == 0:
                inum = struct.unpack_from('<I', node, 24)[0]
                # Ignore unrelated incomplete inode records; the settings inode must be complete.
                if len(node) >= 108:
                    inodes[inum] = struct.unpack_from('<I', node, 104)[0]
            elif typ == 2:
                parent = struct.unpack_from('<I', node, 24)[0]
                inum = struct.unpack_from('<Q', node, 40)[0]
                nlen = struct.unpack_from('<H', node, 50)[0]
                entries[(parent, node[56:56 + nlen].decode())] = inum
            pos += (length + 7) & ~7
    inum = entries[(entries[(1, 'boot')], 'mujina.env')]
    return inodes[inum] & 0o777

def check(label, files):
    helper = files['lib/functions/mujina.sh']
    # Emulate SD and NAND command lines and record the mount command.
    for nand in (False, True):
        script = helper
        with tempfile.TemporaryDirectory() as td:
            t = Path(td)
            (t / 'cmdline').write_text('ubi.mtd=3\n' if nand else 'root=/dev/mmcblk0p2\n')
            (t / 'mounts').write_text('')
            script = script.replace('/proc/cmdline', str(t / 'cmdline'))
            script = script.replace('/proc/mounts', str(t / 'mounts'))
            # Accept the temporary directory in place of the SD block device.
            script = script.replace('[ -b "$MUJINA_BOOT_DEV" ]', '[ -d "$MUJINA_BOOT_DEV" ]')
            script = script.replace('MUJINA_BOOT=/boot', f'MUJINA_BOOT={t}/boot')
            script = script.replace('MUJINA_BOOT_DEV=/dev/mmcblk0p1', f'MUJINA_BOOT_DEV={t}')
            mock = "\nmodprobe() { :; }\nmount() { printf '%s\\n' \"$*\"; }\nmujina_mount_boot\n"
            output = run(script + mock).split()
        if nand:
            assert not output, f'{label}: NAND boot mounted the SD partition: {output}'
        else:
            assert output[:3] == ['-t', 'vfat', '-o'], f'{label}: unexpected mount: {output}'
            options = set(output[3].split(','))
            assert {'fmask=0177', 'dmask=0077'} <= options, f'{label}: boot mount is not private'
            assert not any(o.startswith('umask=') for o in options), f'{label}: conflicting mount mask'

    settings = (
        'MUJINA_POOL_URL="stratum+tcp://alice:pa/ss@pool-test.invalid:3333/path?token=querysecret"\n'
        "MUJINA_FALLBACK_POOL_URL='stratum+tcp://bob:fallbacksecret@backup.invalid:3334'\n"
        'MUJINA_POOL_PASS=separate-password\n'
        'MUJINA_FALLBACK_POOL_PASS=fallback-password\n'
        'MUJINA_POOL_AUTHORITY_PUBKEY=test-authority-key\n'
    )
    # Run the actual boot-log filtering pipeline without collecting system logs.
    boot = files['etc/init.d/mujina-bootlog']
    start = boot.index("\t\tsection \"mujina.env (secrets hidden)\"")
    end = boot.index("\t\tsection \"mujina-minerd service\"", start)
    with tempfile.TemporaryDirectory() as td:
        env = Path(td) / 'mujina.env'
        env.write_text(settings)
        output = run('section() { :; }\n' + boot[start:end].replace('/boot/mujina.env', str(env)))

    init = files['etc/init.d/mujina-minerd']
    start = init.index('\t# Log only the pool')
    end = init.index('\tnote "starting mujina-minerd', start)
    pool = 'stratum+tcp://alice:pa/ss@pool-test.invalid:3333/path?token=querysecret'
    startup = run("pool='" + pool + "'\n" + init[start:end] + '\nprintf "%s\\n" "$pool_log"\n')
    assert startup.strip() == 'stratum+tcp://pool-test.invalid:3333', f'{label}: init log: {startup}'
    assert 'MUJINA_POOL_URL=stratum+tcp://pool-test.invalid:3333' in output, f'{label}: boot log: {output}'
    assert 'MUJINA_FALLBACK_POOL_URL=stratum+tcp://backup.invalid:3334' in output, f'{label}: boot log: {output}'
    for secret in ('alice', 'pa/ss', 'querysecret', 'bob', 'fallbacksecret',
                   'separate-password', 'fallback-password', 'test-authority-key'):
        assert secret not in output + startup, f'{label}: boot or init log exposes credentials'

    # The fallback opt-in must reach the miner only as 0 or 1.
    start = init.index('is_allowed_key() {')
    end = init.index('# Validate listen addresses', start)
    result = run(init[start:end] + """
is_allowed_key MUJINA_ALLOW_UNAUTH_FALLBACK && echo allowed
validate_kv MUJINA_ALLOW_UNAUTH_FALLBACK 0 && echo zero
validate_kv MUJINA_ALLOW_UNAUTH_FALLBACK 1 && echo one
validate_kv MUJINA_ALLOW_UNAUTH_FALLBACK yes || echo invalid
""")
    assert result.split() == ['allowed', 'zero', 'one', 'invalid'], f'{label}: fallback setting: {result}'
    print(f'{label}: /boot is restricted on SD, NAND does not mount SD; logs hide pool credentials')

def main():
    if len(sys.argv) > 3:
        raise SystemExit('usage: check-boot-permissions.py [ROOT [NAND_UBI]]')
    root = Path(sys.argv[1]) if len(sys.argv) >= 2 else HERE / 'rootfs'
    check('SD' if len(sys.argv) >= 2 else 'source', {n: (root / n).read_text() for n in NAMES})
    if len(sys.argv) == 3:
        path = Path(sys.argv[2])
        decoder = runpy.run_path(str(HERE / 'check-dropbear.py'))['nand_files']
        raw = path.read_bytes()
        check('NAND', decoder(raw, NAMES))
        mode = nand_env_mode(raw)
        assert mode == 0o600, f'NAND /boot/mujina.env mode is {mode:04o}, expected 0600'
        print('NAND: /boot/mujina.env mode is 0600')

if __name__ == '__main__':
    try:
        main()
    except (AssertionError, OSError, ValueError, KeyError, StopIteration, IndexError,
            struct.error, subprocess.CalledProcessError) as e:
        print(f'Boot permissions or log redaction check failed: {e}', file=sys.stderr)
        raise SystemExit(1)
