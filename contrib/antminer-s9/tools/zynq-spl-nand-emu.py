#!/usr/bin/env python3
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
"""Minimal Zynq-7010 + Micron MT29F2G08ABAEA (on-die ECC) model for running the
U-Boot SPL NAND boot path in Unicorn, without hardware.

Models: OCM/DDR as RAM, SLCR (boot mode, PLL/DDR poll bits), PS UART1 (prints
console), ARM private/global timers (advance on read), PL353 SMC + NAND
command/data phases (RESET, READID, PARAM, READ0/30h, RNDOUT/E0h, READOOB,
SET/GET FEATURES, STATUS). Pages not given are erased (0xFF), OOB is 0xFF
(good block markers).
"""
import argparse, struct, sys
from unicorn import Uc, UC_ARCH_ARM, UC_MODE_ARM, UC_HOOK_CODE, UcError
from unicorn.arm_const import UC_ARM_REG_PC, UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2, UC_ARM_REG_LR, UC_ARM_REG_SP, UC_CPU_ARM_CORTEX_A9

PAGE = 2048; OOB = 64; PPB = 64

def onfi_crc(data):
    crc = 0x4F4E
    for b in data:
        for i in range(7, -1, -1):
            bit = ((crc >> 15) & 1) ^ ((b >> i) & 1)
            crc = (crc << 1) & 0xffff
            if bit: crc ^= 0x8005
    return crc

def onfi_param_page():
    p = bytearray(256)
    p[0:4] = b'ONFI'
    struct.pack_into('<H', p, 4, 0x0002)          # ONFI 1.0
    struct.pack_into('<H', p, 6, 0x0010)          # features
    struct.pack_into('<H', p, 8, 0x0004)          # opt cmds (get/set features)
    p[32:44] = b'MICRON      '
    p[44:64] = b'MT29F2G08ABAEAWP    '
    p[64] = 0x2c
    struct.pack_into('<I', p, 80, PAGE)
    struct.pack_into('<H', p, 84, OOB)
    struct.pack_into('<I', p, 86, 512)
    struct.pack_into('<H', p, 90, 16)
    struct.pack_into('<I', p, 92, PPB)
    struct.pack_into('<I', p, 96, 2048)
    p[100] = 1
    p[101] = 0x23                                  # 3 row, 2 col cycles
    p[102] = 1                                     # bits per cell
    struct.pack_into('<H', p, 103, 40)             # max bad blocks per LUN
    p[105] = 1; p[106] = 5                         # endurance 1x10^5
    p[107] = 1                                     # guaranteed valid blocks
    struct.pack_into('<H', p, 108, 1)
    p[110] = 4                                     # programs per page
    p[112] = 4                                     # ECC bits
    p[128] = 10
    struct.pack_into('<H', p, 129, 0x003f)         # timing modes 0-5
    struct.pack_into('<H', p, 133, 600)            # tPROG
    struct.pack_into('<H', p, 135, 3000)           # tBERS
    struct.pack_into('<H', p, 137, 25)             # tR
    struct.pack_into('<H', p, 139, 100)            # tCCS
    struct.pack_into('<H', p, 254, onfi_crc(p[:254]))
    return bytes(p) * 3

class Nand:
    def __init__(self):
        self.parts = []      # (offset, bytes)
        self.oob = {}        # page -> 64-byte OOB override
        self.datapages = {}  # page -> 2048-byte data override
        self.writes = []     # (cmd, page) program/erase attempts
        self.buf = b''; self.col = 0; self.state = None; self.addr = []
        self.features = {0x90: bytearray(4), 0x01: bytearray(4)}
        self.feat_addr = 0; self.feat_wr = bytearray()
        self.log = []; self.reads = 0
    def add(self, off, data): self.parts.append((off, data))
    def page(self, n):
        off = n * PAGE
        out = bytearray(b'\xff' * (PAGE + OOB))
        for o, d in self.parts:
            if o <= off < o + len(d) or (off <= o < off + PAGE):
                s = max(off, o); e = min(off + PAGE, o + len(d))
                if s < e: out[s - off:e - off] = d[s - o:e - o]
        if n in self.datapages: out[:PAGE] = self.datapages[n]
        if n in self.oob: out[PAGE:] = self.oob[n]
        return bytes(out)
    def add_bbt(self, version=1):
        # Linux/U-Boot pl35x on-die BBT layout: pattern at OOB[4:8], version at OOB[20]
        table = b'\xff' * 512           # 2 bits/block, all good
        for blk, pat in ((2047, b'Bbt0'), (2046, b'1tbB')):
            pg = blk * PPB
            oob = bytearray(b'\xff' * OOB); oob[4:8] = pat; oob[20] = version
            self.oob[pg] = bytes(oob)
            self.datapages[pg] = table + b'\xff' * (PAGE - len(table))
    def cmd(self, start, end, end_valid, cycles, value):
        # One AXI write in command phase. value carries up to 4 address bytes.
        if self.state == ('addr2', start):
            self.addr += list(struct.pack('<I', value))[:self.pending]
            self.state = None
            return self.exec(start, end, end_valid, self.addr)
        nb = min(cycles, 4)
        self.addr = list(struct.pack('<I', value & 0xffffffff))[:nb]
        if cycles > 4:
            self.pending = cycles - 4; self.state = ('addr2', start); return
        return self.exec(start, end, end_valid, self.addr)
    def exec(self, start, end, end_valid, a):
        self.log.append((start, end if end_valid else None, bytes(a)))
        if start == 0xff: self.buf = b''; self.col = 0
        elif start == 0x90:
            self.buf = (bytes([0x2c, 0xda, 0x90, 0x95, 0x06]) if a[0] == 0 else b'ONFI') + b'\x00' * 8; self.col = 0
        elif start == 0xec: self.buf = onfi_param_page(); self.col = 0
        elif start == 0x00:
            col = a[0] | (a[1] << 8); page = a[2] | (a[3] << 8) | (a[4] << 16)
            self.buf = self.page(page); self.col = col; self.reads += 1
            self.cur_page = page
        elif start == 0x05: self.col = a[0] | (a[1] << 8)
        elif start == 0x70: self.buf = b'\xe0' * 4; self.col = 0
        elif start == 0xee: self.buf = bytes(self.features.get(a[0], bytearray(4))) ; self.col = 0
        elif start == 0xef: self.feat_addr = a[0]; self.feat_wr = bytearray()
        elif start in (0x80, 0x60, 0x85):
            self.writes.append((hex(start), bytes(a).hex())); self.buf = b''
        else: self.log.append(('UNHANDLED', hex(start)))
    def data_read(self, size):
        b = self.buf[self.col:self.col + size]
        b = b + b'\xff' * (size - len(b)); self.col += size
        return int.from_bytes(b, 'little')
    def data_write(self, size, value):
        if self.log and self.log[-1][0] == 0xef and len(self.feat_wr) < 4:
            self.feat_wr += value.to_bytes(size, 'little')
            if len(self.feat_wr) >= 4:
                self.features[self.feat_addr] = bytearray(self.feat_wr[:4])

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--boot-bin', required=True)
    ap.add_argument('--nand', action='append', default=[], help='offset:file')
    ap.add_argument('--boot-mode', type=lambda x: int(x, 0), default=0x4)
    ap.add_argument('--max-insns', type=int, default=400_000_000)
    ap.add_argument('--stop-at', type=lambda x: int(x, 0), default=0x4000000)
    ap.add_argument('--bbt', action='store_true', help='pre-load a Linux-format on-flash BBT')
    ap.add_argument('--dump-dtb', default='')
    args = ap.parse_args()

    bb = open(args.boot_bin, 'rb').read()
    src, ln = struct.unpack_from('<I', bb, 0x30)[0], struct.unpack_from('<I', bb, 0x34)[0]
    fsbl = bb[src:src + ln]
    nand = Nand()
    for spec in args.nand:
        o, f = spec.split(':', 1); nand.add(int(o, 0), open(f, 'rb').read())

    if args.bbt: nand.add_bbt()
    uc = Uc(UC_ARCH_ARM, UC_MODE_ARM, cpu=UC_CPU_ARM_CORTEX_A9)
    uc.mem_map(0x0, 0x20000000)                  # OCM low + DDR (512 MiB)
    uc.mem_map(0xFFFC0000, 0x40000)              # OCM high
    uc.mem_write(0, fsbl)

    regs = {}
    uart = bytearray()
    t = {'gt': 0, 'pt': 0xffffffff}
    def slcr_r(u, off, size, _):
        a = 0xF8000000 + off
        if a == 0xF800025C: return args.boot_mode
        if a == 0xF8000530: return 0x03722093
        if a in (0xF800010C, 0xF8000B74, 0xF8006054): return 0xffffffff
        return regs.get(a, 0)
    def slcr_w(u, off, size, v, _): regs[0xF8000000 + off] = v
    def mp_r(u, off, size, _):
        a = 0xF8F00000 + off
        if a == 0xF8F00200: t['gt'] = (t['gt'] + 2000) & 0xffffffffffffffff; return t['gt'] & 0xffffffff
        if a == 0xF8F00204: return t['gt'] >> 32
        if a == 0xF8F00604: t['pt'] = (t['pt'] - 2000) & 0xffffffff; return t['pt']
        if 0xF8F02000 <= a < 0xF8F03000: return 0       # PL310: ops complete
        return regs.get(a, 0)
    def mp_w(u, off, size, v, _): regs[0xF8F00000 + off] = v
    def periph_r(u, off, size, _):
        a = 0xE0000000 + off
        if a in (0xE000102C, 0xE000002C): return 0x8 | 0x2   # TX empty, RX empty
        if a == 0xE000E000: return 0xffffffff                  # SMC csr: raw int ready
        if a == 0xE000E400: return 0                           # ECC not busy
        if a == 0xE000B008: return 0x4                         # GEM MDIO idle
        if a == 0xE000B034: return 0x0000ffff                  # no PHY
        return regs.get(a, 0)
    def periph_w(u, off, size, v, _):
        a = 0xE0000000 + off
        if a in (0xE0001030, 0xE0000030): uart.append(v & 0xff); return
        regs[a] = v
    def nand_r(u, off, size, _):
        if off & (1 << 19): return nand.data_read(size)
        return 0
    def nand_w(u, off, size, v, _):
        if off & (1 << 19): nand.data_write(size, v); return
        start = (off >> 3) & 0xff; end = (off >> 11) & 0xff
        ev = (off >> 20) & 1; cyc = (off >> 21) & 7
        nand.cmd(start, end, ev, cyc, v)
    uc.mmio_map(0xE0000000, 0x00400000, periph_r, None, periph_w, None)
    uc.mmio_map(0xE1000000, 0x01000000, nand_r, None, nand_w, None)
    uc.mmio_map(0xF8000000, 0x00010000, slcr_r, None, slcr_w, None)
    uc.mmio_map(0xF8F00000, 0x00003000, mp_r, None, mp_w, None)
    uc.mmio_map(0xF8800000, 0x00100000, lambda *a: 0, None, lambda *a: None, None)

    result = {'why': 'insn-limit'}
    started = {'n': 0}
    def at_reset(u, addr, size, _):
        started['n'] += 1
        if started['n'] > 1:
            result['why'] = 'RESET-LOOP: jumped back to 0x0 (SPL restarted)'
            result['lr'] = u.reg_read(UC_ARM_REG_LR); u.emu_stop()
    def at_stop(u, addr, size, _):
        result['why'] = 'REACHED 0x%08x' % addr
        result['r0r1r2'] = (u.reg_read(UC_ARM_REG_R0), u.reg_read(UC_ARM_REG_R1), u.reg_read(UC_ARM_REG_R2))
        u.emu_stop()
    uc.hook_add(UC_HOOK_CODE, at_reset, begin=0, end=0)
    uc.hook_add(UC_HOOK_CODE, at_stop, begin=args.stop_at, end=args.stop_at)
    try:
        uc.emu_start(0, 0xffffffff, count=args.max_insns)
    except UcError as e:
        result['why'] = 'CPU fault: %s at pc=0x%08x' % (e, uc.reg_read(UC_ARM_REG_PC))
    pc = uc.reg_read(UC_ARM_REG_PC)
    print('=== UART console ===')
    print(uart.decode(errors='replace'))
    print('=== result ===')
    print(result['why'], 'pc=0x%08x' % pc, ('lr=0x%08x' % result['lr']) if 'lr' in result else '')
    print('NAND page reads:', nand.reads, 'commands:', len(nand.log), 'features[0x90]=', nand.features[0x90].hex())
    print('NAND program/erase attempts:', len(nand.writes), nand.writes[:6])
    if 'r0r1r2' in result:
        r0, r1, r2 = result['r0r1r2']
        print('entry regs r0=0x%x r1=0x%x (machid) r2=0x%x (dtb)' % (r0, r1, r2))
        if args.dump_dtb:
            hdr = bytes(uc.mem_read(r2, 8))
            if hdr[:4] == b'\xd0\x0d\xfe\xed':
                sz = struct.unpack('>I', hdr[4:8])[0]
                open(args.dump_dtb, 'wb').write(bytes(uc.mem_read(r2, sz)))
                print('dtb dumped', sz, 'bytes')
    print('SMC set_cycles (0xE000E014) =', hex(regs.get(0xE000E014, -1)) if 0xE000E014 in regs else 'never written (inherits BootROM value)')
    return uc, result

if __name__ == '__main__':
    uc, result = main()
    import os
    chk = os.environ.get('VERIFY_UBOOT_IMG')
    if chk and result['why'].startswith('REACHED'):
        img = open(chk, 'rb').read()
        hdr_load = struct.unpack_from('>I', img, 16)[0]
        payload = img[64:]
        mem = bytes(uc.mem_read(hdr_load, len(payload)))
        print('u-boot.img payload in DDR @0x%08x matches: %s' % (hdr_load, mem == payload))
