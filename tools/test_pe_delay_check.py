import struct, sys, os, tempfile
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pe_delay_check import check

BASE = 0x1000
class Builder:
    def __init__(self):
        self.buf = bytearray(0x2000)
        self.pos = 0x400  # offset in section; leave room before tables for stray slots
    def alloc(self, n, align=8):
        self.pos = (self.pos + align - 1) // align * align
        off = self.pos; self.pos += n; return off
    def rva(self, off): return BASE + off
    def put(self, off, data): self.buf[off:off+len(data)] = data
    def cstr(self, s):
        off = self.alloc(len(s)+1, 1); self.put(off, s.encode()+b"\0"); return self.rva(off)
    def hint_name(self, name):
        off = self.alloc(2+len(name)+1, 2); self.put(off, struct.pack("<H",0)+name.encode()+b"\0"); return self.rva(off)
    def thunk_table(self, values):
        off = self.alloc(8*(len(values)+1))
        for i,v in enumerate(values): struct.pack_into("<Q", self.buf, off+i*8, v)
        struct.pack_into("<Q", self.buf, off+len(values)*8, 0)
        return self.rva(off), off
    def build(self, eager, delay):
        # eager: [(dll,[fns])]; delay: [(dll,[fns], opts)]
        imp_off = self.alloc(20*(len(eager)+1))
        for i,(dll,fns) in enumerate(eager):
            int_rva,_ = self.thunk_table([self.hint_name(f) for f in fns])
            iat_rva,_ = self.thunk_table([0x1111+i for i in range(len(fns))])
            struct.pack_into("<IIIII", self.buf, imp_off+i*20, int_rva,0,0,self.cstr(dll),iat_rva)
        dly_off = self.alloc(32*(len(delay)+1))
        for i,(dll,fns,opts) in enumerate(delay):
            int_vals = [self.hint_name(f) for f in fns]
            iat_vals = [BASE+0x80+i*16 for i in range(len(fns))]
            if opts.get("hole"):
                int_vals.insert(1,0); iat_vals.insert(1,0)
            self.alloc(64)  # .didat$4/$5 separation, room for stray slots
            int_rva,int_off = self.thunk_table(int_vals)
            self.alloc(64)
            iat_rva,iat_off = self.thunk_table(iat_vals)
            if opts.get("stray_before_iat"):
                # NULL separator then stray slot at rvaIAT-16, INT stray at rvaINT-16
                struct.pack_into("<Q", self.buf, iat_off-8, 0)
                struct.pack_into("<Q", self.buf, iat_off-16, BASE+0x100)
                struct.pack_into("<Q", self.buf, int_off-8, 0)
                struct.pack_into("<Q", self.buf, int_off-16, self.hint_name("SystemFunction036"))
            struct.pack_into("<IIIIIIII", self.buf, dly_off+i*32, 1, self.cstr(dll), 0, iat_rva, int_rva, 0,0,0)
        # headers
        hdr = bytearray(0x200)
        hdr[0:2]=b"MZ"; struct.pack_into("<I",hdr,0x3C,0x80)
        hdr[0x80:0x84]=b"PE\0\0"
        struct.pack_into("<HHIIIHH",hdr,0x84,0x8664,1,0,0,0,240,0)
        opt=0x98; struct.pack_into("<H",hdr,opt,0x20B)
        dd=opt+112
        struct.pack_into("<II",hdr,dd+1*8,self.rva(imp_off),20*(len(eager)+1))
        struct.pack_into("<II",hdr,dd+13*8,self.rva(dly_off),32*(len(delay)+1))
        sec=opt+240; hdr[sec:sec+8]=b".rdata\0\0"
        struct.pack_into("<IIII",hdr,sec+8,0x2000,BASE,0x2000,0x200); struct.pack_into("<I",hdr,sec+36,0x20000000); struct.pack_into("<Q",hdr,opt+24,0x140000000)
        return bytes(hdr)+bytes(self.buf)

def run(name, data, expect):
    fd, p = tempfile.mkstemp(prefix=f"{name}-", suffix=".exe")
    with os.fdopen(fd, "wb") as f:
        f.write(data)
    try:
        r = check(p, expect)
    finally:
        os.unlink(p)
    print(name, "pass=", r["pass"], "errors=", r["errors"])
    return r

b=Builder(); good=b.build([("kernel32.dll",["CreateProcessW"]),("advapi32.dll",["OpenProcessToken"])],
    [("winhttp.dll",["WinHttpOpen"],{}),("USER32.dll",["GetForegroundWindow"],{})])
assert run("good",good,["winhttp.dll","user32.dll"])["pass"]

b=Builder(); stray=b.build([("kernel32.dll",["CreateProcessW"])],
    [("advapi32.dll",["OpenProcessToken","GetTokenInformation"],{"stray_before_iat":True})])
r=run("stray",stray,["advapi32.dll"]); assert not r["pass"] and any("before rvaIAT" in e for e in r["errors"])

b=Builder(); hole=b.build([], [("advapi32.dll",["A","B"],{"hole":True})])
r=run("hole",hole,["advapi32.dll"]); assert not r["pass"]

b=Builder(); both=b.build([("ADVAPI32.dll",["SystemFunction036"])],[("advapi32.dll",["OpenProcessToken"],{})])
r=run("both",both,["advapi32.dll"]); assert not r["pass"] and any("BOTH" in e for e in r["errors"])

b=Builder(); dup=b.build([], [("advapi32.dll",["A"],{}),("ADVAPI32.dll",["B"],{})])
r=run("dup",dup,["advapi32.dll"]); assert not r["pass"] and any("exactly 1" in e for e in r["errors"])

# Exact-set gate: an unexpected extra delay descriptor (clean layout)
# must fail, so a future /DELAYLOAD addition cannot slip past the gate
# that claims to expect exactly the A2 six.
b=Builder(); extra=b.build([("kernel32.dll",["CreateProcessW"])],
    [("winhttp.dll",["WinHttpOpen"],{}),("advapi32.dll",["OpenProcessToken"],{})])
r=run("extra",extra,["winhttp.dll"]); assert not r["pass"] and any("unexpected delay" in e for e in r["errors"])

# A duplicated expected name (case-insensitive) is a gate misconfiguration
# and must fail closed rather than silently dedupe.
r=run("dupexpect",good,["winhttp.dll","WINHTTP.dll","user32.dll"])
assert not r["pass"] and any("duplicate expected" in e for e in r["errors"])

print("ALL SYNTHETIC TESTS PASS")
