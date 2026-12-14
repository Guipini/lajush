#!/usr/bin/env python3
"""PE delay-import safety check for lajush #26 A2/A2b (Windows MSVC).

Why this exists: link.exe matches /DELAYLOAD case-insensitively and can
merge import libraries that name the same DLL with different casing
(e.g. advapi32.dll from windows-sys raw-dylib and ADVAPI32.dll from a
classic import library) into ONE delay descriptor, while sorting the
.didat subsections case-sensitively. The result can place a delay-IAT
slot BEFORE the descriptor's rvaIAT (negative index in delayimp's
IndexFromPImgThunkData, truncated to unsigned -> wild read ->
0xC0000005 on first call), or leave a NULL separator hole inside the
merged IAT/INT range. Link order decides which. Zero linker warnings.

This checker therefore refuses (exit 1) unless, for every expected
delay-loaded DLL:
  * the delay descriptors are exactly the expected set (no extra
    delay-loaded DLL, no duplicated expected name);
  * exactly one delay descriptor matches case-insensitively;
  * no eager import descriptor matches case-insensitively;
  * delay IAT and INT have equal, non-zero counts, are contiguous
    from rvaIAT/rvaINT, contain no NULL hole before the terminator,
    and every INT entry resolves to a hint/name (or ordinal);
  * no unaccounted non-NULL thunk slot sits immediately before
    rvaIAT/rvaINT (the negative-index layout), allowing for the
    single NULL separator link.exe emits between case-variant
    subsections.
It also refuses any DLL that is both eager and delay-loaded.

Usage:
  pe_delay_check.py <lajush.exe> --expect-delay winhttp.dll,ws2_32.dll,...
Prints a JSON report; exit 0 only if every check passes.
"""
import argparse
import json
import struct
import sys


class PE:
    def __init__(self, data: bytes):
        self.d = data
        if data[:2] != b"MZ":
            raise ValueError("not a PE (no MZ)")
        pe_off = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe_off:pe_off + 4] != b"PE\0\0":
            raise ValueError("not a PE (no PE signature)")
        coff = pe_off + 4
        self.machine, nsec = struct.unpack_from("<HH", data, coff)
        opt_size = struct.unpack_from("<H", data, coff + 16)[0]
        opt = coff + 20
        magic = struct.unpack_from("<H", data, opt)[0]
        self.is64 = magic == 0x20B
        if magic not in (0x20B, 0x10B):
            raise ValueError(f"bad optional-header magic {magic:#x}")
        self.image_base = struct.unpack_from("<Q" if self.is64 else "<I", data, opt + (24 if self.is64 else 28))[0]
        dd_base = opt + (112 if self.is64 else 96)
        self.dirs = []
        for i in range(16):
            rva, size = struct.unpack_from("<II", data, dd_base + i * 8)
            self.dirs.append((rva, size))
        sec_base = opt + opt_size
        self.sections = []
        for i in range(nsec):
            off = sec_base + i * 40
            name = data[off:off + 8].split(b"\0")[0].decode("ascii", "replace")
            vsize, vaddr, raw_size, raw_ptr = struct.unpack_from("<IIII", data, off + 8)
            chars = struct.unpack_from("<I", data, off + 36)[0]
            self.sections.append({
                "name": name, "vaddr": vaddr, "vsize": vsize,
                "raw_ptr": raw_ptr, "raw_size": raw_size, "chars": chars,
            })

    def rva_to_off(self, rva: int):
        for s in self.sections:
            span = max(s["vsize"], s["raw_size"])
            if s["vaddr"] <= rva < s["vaddr"] + span:
                return s["raw_ptr"] + (rva - s["vaddr"])
        if rva < len(self.d):  # headers
            return rva
        return None

    def cstr(self, rva: int):
        off = self.rva_to_off(rva)
        if off is None:
            return None
        end = self.d.find(b"\0", off)
        if end < 0:
            return None
        return self.d[off:end].decode("ascii", "replace")

    def u32(self, rva: int):
        off = self.rva_to_off(rva)
        return None if off is None else struct.unpack_from("<I", self.d, off)[0]

    def thunk(self, rva: int):
        off = self.rva_to_off(rva)
        if off is None:
            return None
        if self.is64:
            return struct.unpack_from("<Q", self.d, off)[0]
        return struct.unpack_from("<I", self.d, off)[0]

    @property
    def thunk_size(self):
        return 8 if self.is64 else 4

    def thunk_names(self, table_rva: int, limit=4096):
        """Names until NULL terminator; also returns raw entries."""
        names, raw = [], []
        for i in range(limit):
            v = self.thunk(table_rva + i * self.thunk_size)
            if v is None:
                break
            raw.append(v)
            if v == 0:
                break
            ordinal_flag = 1 << (63 if self.is64 else 31)
            if v & ordinal_flag:
                names.append(f"#{v & 0xFFFF}")
            else:
                hint_name_rva = v & 0x7FFFFFFF
                name = self.cstr(hint_name_rva + 2)
                names.append(name if name else f"<bad hint/name rva {hint_name_rva:#x}>")
        return names, raw

    def eager_imports(self):
        rva, _ = self.dirs[1]
        out = []
        if not rva:
            return out
        i = 0
        while True:
            off = self.rva_to_off(rva + i * 20)
            if off is None:
                break
            oft, _, _, name_rva, ft = struct.unpack_from("<IIIII", self.d, off)
            if oft == 0 and name_rva == 0 and ft == 0:
                break
            names, _ = self.thunk_names(oft or ft)
            out.append({"dll": self.cstr(name_rva), "functions": names,
                        "rva_int": oft, "rva_iat": ft})
            i += 1
            if i > 512:
                break
        return out

    def delay_imports(self):
        rva, _ = self.dirs[13]
        out = []
        if not rva:
            return out
        i = 0
        while True:
            off = self.rva_to_off(rva + i * 32)
            if off is None:
                break
            attrs, name_rva, hmod, iat, int_, bound, unload, ts = \
                struct.unpack_from("<IIIIIIII", self.d, off)
            if attrs == 0 and name_rva == 0 and iat == 0 and int_ == 0:
                break
            int_names, int_raw = self.thunk_names(int_)
            _, iat_raw = self.thunk_names(iat)
            out.append({
                "dll": self.cstr(name_rva), "attrs": attrs,
                "rva_iat": iat, "rva_int": int_,
                "rva_hmod": hmod, "rva_bound_iat": bound,
                "rva_unload_iat": unload,
                "functions": int_names,
                "iat_entries": iat_raw, "int_entries": int_raw,
            })
            i += 1
            if i > 512:
                break
        return out

    def _looks_like_thunk(self, value, kind):
        """Shape test so string/descriptor bytes before a table are not
        mistaken for stray thunk slots. INT entries must resolve to a
        printable hint/name; IAT entries must point (as RVA or VA) into
        an executable section (the tail-merge stub)."""
        if kind == "int":
            if value >> 32:
                return False
            name = self.cstr((value & 0x7FFFFFFF) + 2)
            return bool(name) and all(32 <= ord(c) < 127 for c in name)
        for cand in (value, value - self.image_base):
            if cand <= 0 or cand >> 32:
                continue
            for sec in self.sections:
                span = max(sec["vsize"], sec["raw_size"])
                if sec["vaddr"] <= cand < sec["vaddr"] + span and sec["chars"] & 0x20000000:
                    return True
        return False

    def slots_before(self, table_rva: int, accounted_ranges, kind="iat", window=32):
        """Thunk-shaped slots immediately before table_rva that no known
        descriptor accounts for. Tolerates one NULL separator between a
        stray slot and the table (the case-variant layout). Stops at
        accounted ranges and at the containing section start.
        Returns list of (slot_index_relative, value)."""
        sec_start = 0
        for sec in self.sections:
            span = max(sec["vsize"], sec["raw_size"])
            if sec["vaddr"] <= table_rva < sec["vaddr"] + span:
                sec_start = sec["vaddr"]
                break
        stray = []
        seen_null = False
        for k in range(1, window + 1):
            rva = table_rva - k * self.thunk_size
            if rva < sec_start or rva <= 0:
                break
            if any(a <= rva < b for a, b in accounted_ranges):
                break
            v = self.thunk(rva)
            if v is None:
                break
            if v == 0:
                if seen_null:
                    break
                seen_null = True
                continue
            if not self._looks_like_thunk(v, kind):
                break
            stray.append((-k, v))
            seen_null = False
        return stray


def check(path: str, expected_delay):
    pe = PE(open(path, "rb").read())
    eager = pe.eager_imports()
    delay = pe.delay_imports()
    errors, warnings = [], []

    def ci(name):
        return (name or "").lower()

    eager_by = {}
    for e in eager:
        eager_by.setdefault(ci(e["dll"]), []).append(e)
    delay_by = {}
    for d in delay:
        delay_by.setdefault(ci(d["dll"]), []).append(d)

    # Any DLL both eager and delay-loaded defeats the delay-load.
    for name in sorted(set(eager_by) & set(delay_by)):
        errors.append(f"{name}: present in BOTH eager and delay imports")

    accounted = []
    for idx, desc_size in ((1, 20), (13, 32)):
        rva, size = pe.dirs[idx]
        if rva:
            accounted.append((rva, rva + max(size, desc_size)))
    for e in eager:
        for key in ("rva_int", "rva_iat"):
            if e[key]:
                accounted.append((e[key], e[key] + (len(e["functions"]) + 1) * pe.thunk_size))
    for d in delay:
        for key in ("rva_iat", "rva_int"):
            n = max(len(d["iat_entries"]), len(d["int_entries"]))
            accounted.append((d[key], d[key] + (n + 1) * pe.thunk_size))

    for d in delay:
        dll = d["dll"]
        iat, int_ = d["iat_entries"], d["int_entries"]
        # Entries include the NULL terminator when present.
        if not iat or iat[-1] != 0:
            errors.append(f"{dll}: delay IAT has no NULL terminator in range")
        if not int_ or int_[-1] != 0:
            errors.append(f"{dll}: delay INT has no NULL terminator in range")
        iat_body, int_body = iat[:-1], int_[:-1]
        if len(iat_body) != len(int_body):
            errors.append(
                f"{dll}: delay IAT count {len(iat_body)} != INT count {len(int_body)} "
                "(NULL hole or merged case-variant subsections)")
        if 0 in iat_body:
            errors.append(f"{dll}: NULL hole inside delay IAT at index {iat_body.index(0)}")
        if 0 in int_body:
            errors.append(f"{dll}: NULL hole inside delay INT at index {int_body.index(0)}")
        if not int_body:
            errors.append(f"{dll}: delay descriptor with zero functions")
        # A NULL hole truncates both tables at the hole; the entries
        # after it then sit past the apparent terminator. Flag any
        # thunk-shaped slot immediately after the terminator that no
        # other descriptor accounts for.
        for label, rva, entries, kind in (
                ("IAT", d["rva_iat"], iat, "iat"),
                ("INT", d["rva_int"], int_, "int")):
            if entries and entries[-1] == 0:
                after_rva = rva + len(entries) * pe.thunk_size
                own_ranges = [(d["rva_iat"], d["rva_iat"] + (len(iat) + 1) * pe.thunk_size),
                              (d["rva_int"], d["rva_int"] + (len(int_) + 1) * pe.thunk_size)]
                if not any(a <= after_rva < b for a, b in accounted
                           if (a, b) not in own_ranges):
                    v = pe.thunk(after_rva)
                    if v and pe._looks_like_thunk(v, kind):
                        errors.append(
                            f"{dll}: thunk-shaped {label} entry after NULL "
                            "terminator (NULL hole inside merged table)")
        for fn in d["functions"]:
            if fn.startswith("<bad"):
                errors.append(f"{dll}: unresolvable INT entry {fn}")
        # Negative-index layout: stray slots before rvaIAT / rvaINT.
        for label, rva, kind, n in (("rvaIAT", d["rva_iat"], "iat", len(iat)),
                                    ("rvaINT", d["rva_int"], "int", len(int_))):
            own_range = (rva, rva + (n + 1) * pe.thunk_size)
            others = [r for r in accounted if r != own_range]
            stray = pe.slots_before(rva, others, kind=kind)
            if stray:
                errors.append(
                    f"{dll}: {len(stray)} unaccounted thunk slot(s) before {label} "
                    f"at relative indices {[s[0] for s in stray]} "
                    "(mixed-case merge / negative delayimp index risk)")

    # Exact-set gate: when an expected set is given, the delay descriptors
    # must be exactly that set (case-insensitive). An extra delay-loaded
    # DLL with a clean layout still fails, so a future /DELAYLOAD addition
    # cannot slip past a gate that claims to expect exactly the A2 six.
    # A duplicated expected name is a gate misconfiguration: fail closed.
    expected_ci = [ci(w) for w in expected_delay]
    for w in sorted(set(expected_ci)):
        if expected_ci.count(w) > 1:
            errors.append(f"{w}: duplicate expected delay name in gate list")
    if expected_ci:
        for name in sorted(set(delay_by) - set(expected_ci)):
            errors.append(
                f"{name}: unexpected delay descriptor not in expected set "
                f"{sorted(set(expected_ci))}")

    for want in expected_delay:
        w = ci(want)
        matches = delay_by.get(w, [])
        if len(matches) != 1:
            errors.append(
                f"{want}: expected exactly 1 delay descriptor (case-insensitive), "
                f"found {len(matches)}")
        if w in eager_by:
            errors.append(f"{want}: still eager-imported as "
                          f"{[e['dll'] for e in eager_by[w]]}; delay-load defeated")

    report = {
        "file": path,
        "machine": hex(pe.machine),
        "eager": {e["dll"]: e["functions"] for e in eager},
        "delay": {d["dll"]: d["functions"] for d in delay},
        "expected_delay": expected_delay,
        "errors": errors,
        "warnings": warnings,
        "pass": not errors,
    }
    return report


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("exe")
    ap.add_argument("--expect-delay", default="",
                    help="comma-separated DLL names that must be delay-loaded")
    args = ap.parse_args(argv)
    expected = [s.strip() for s in args.expect_delay.split(",") if s.strip()]
    try:
        report = check(args.exe, expected)
    except Exception as e:  # fail closed
        print(json.dumps({"file": args.exe, "pass": False,
                          "errors": [f"PE parse failed: {e}"]}, indent=2))
        return 1
    print(json.dumps(report, indent=2))
    return 0 if report["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
