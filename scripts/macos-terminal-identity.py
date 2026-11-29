#!/usr/bin/env python3
"""Give the embedded macOS terminal service (herdr-core) Muqun's identity.

macOS names the program in privacy prompts (Documents, Desktop, Downloads,
external disks) after the executable, explains the request with the usage
strings of the Info.plist embedded in it, and keys the user's grant to its
code signature. Upstream ships herdr-core signed with its own Developer ID and
a plist that speaks of "Herdr". This rewrites that embedded plist in place --
same section, same size, nothing else in the binary changes -- and re-signs
the executable with Muqun's Developer ID under a stable identifier, so the
prompts say "Muqun Terminal" and a grant survives every later update.

    macos-terminal-identity.py <rust-target> <out-binary> <signing-identity> [<keychain>]

Reads the archive `scripts/fetch-herdr-core.sh <rust-target>` verified against
herdr-core.pin, writes the re-signed executable to <out-binary> for
`MUQUN_HERDR_CORE_BINARY`. macOS only (codesign). Without a Developer ID the
build keeps upstream's bytes; never ship an ad-hoc-signed copy, whose grants
macOS forgets on every update.
"""
import plistlib
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

IDENTIFIER = "dev.osuki.muqun.terminal"
NAME = "Muqun Terminal"
KEYS = {"aarch64-apple-darwin": "macos-aarch64", "x86_64-apple-darwin": "macos-x86_64"}
LC_SEGMENT_64 = 0x19


def info_plist_section(data: bytes) -> tuple[int, int]:
    """File offset and size of `__TEXT,__info_plist` in a thin 64-bit Mach-O."""
    magic, _, _, _, ncmds, _, _, _ = struct.unpack_from("<IiiIIIII", data, 0)
    if magic != 0xFEEDFACF:
        raise SystemExit("not a thin 64-bit Mach-O executable")
    at = 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, at)
        if cmd == LC_SEGMENT_64 and data[at + 8 : at + 24].rstrip(b"\0") == b"__TEXT":
            nsects = struct.unpack_from("<I", data, at + 64)[0]
            for i in range(nsects):
                sect = at + 72 + i * 80
                if data[sect : sect + 16].rstrip(b"\0") == b"__info_plist":
                    _, size64, offset = struct.unpack_from("<QQI", data, sect + 32)
                    return offset, size64
        at += size
    raise SystemExit("no __TEXT,__info_plist section to rewrite")


def muqun_plist(upstream: dict) -> dict:
    plist = dict(upstream)
    plist.update(
        CFBundleIdentifier=IDENTIFIER,
        CFBundleName=NAME,
        CFBundleDisplayName=NAME,
        CFBundleExecutable=NAME,
    )
    for key, value in upstream.items():
        if key.endswith("UsageDescription") and isinstance(value, str):
            plist[key] = re.sub(r"\bHerdr\b", "Muqun", value)
    return plist


def rewrite(data: bytearray) -> dict:
    offset, size = info_plist_section(data)
    original = bytes(data[offset : offset + size])
    upstream = plistlib.loads(original.rstrip(b"\0"))
    new = plistlib.dumps(muqun_plist(upstream), fmt=plistlib.FMT_XML, sort_keys=True)
    # Same length as the section: pad with XML whitespace before </plist>.
    tail = b"</plist>\n"
    assert new.endswith(tail)
    keep_nul = original.endswith(b"\0")
    room = size - len(new) - int(keep_nul)
    if room < 0:
        raise SystemExit(f"rewritten Info.plist is {-room} bytes too long for its section")
    new = new[: -len(tail)] + b" " * room + tail + (b"\0" if keep_nul else b"")
    assert len(new) == size
    data[offset : offset + size] = new
    return plistlib.loads(new.rstrip(b"\0"))


FORBIDDEN = {
    "com.apple.security.get-task-allow",
    "com.apple.security.cs.debugger",
    "com.apple.security.cs.disable-library-validation",
    "com.apple.security.cs.allow-unsigned-executable-memory",
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.disable-executable-page-protection",
}


def reviewed_entitlements(root: Path, upstream: dict) -> dict:
    """The entitlements to sign with: upstream's, filtered by the reviewed
    `herdr-core.entitlements`. Fails on anything unreviewed or forbidden."""
    keep, drop = set(), set()
    for line in (root / "herdr-core.entitlements").read_text().splitlines():
        words = line.split("#", 1)[0].split()
        if words:
            if len(words) != 2 or words[0] not in ("keep", "drop"):
                raise SystemExit(f"herdr-core.entitlements: bad line {line!r}")
            (keep if words[0] == "keep" else drop).add(words[1])
    if bad := (keep | set(upstream)) & FORBIDDEN:
        raise SystemExit(f"refusing debugging/injection entitlements: {sorted(bad)}")
    if unknown := set(upstream) - keep - drop:
        raise SystemExit(f"upstream herdr-core asks for unreviewed entitlements {sorted(unknown)}; "
                         "review them in herdr-core.entitlements")
    signed = {key: upstream[key] for key in sorted(keep & set(upstream))}
    if any(value is not True for value in signed.values()):
        raise SystemExit(f"expected boolean entitlements: {signed}")
    print("entitlements signed:", ", ".join(signed) or "(none)")
    print("entitlements dropped:", ", ".join(sorted(set(upstream) - keep)) or "(none)")
    return signed


def run(*args: str) -> str:
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def main() -> None:
    target, out, identity, *rest = sys.argv[1:]
    keychain = rest[0] if rest else None
    root = Path(__file__).resolve().parent.parent
    pin = (root / "herdr-core.pin").read_text()
    version = re.search(r"^version (\S+)", pin, re.M).group(1)
    archive = root / f"vendor/herdr-core/{version}/herdr-core-{KEYS[target]}.tar.gz"
    with tempfile.TemporaryDirectory() as scratch:
        with tarfile.open(archive) as tar:
            member = next(m for m in tar.getmembers() if Path(m.name).name == "herdr-core")
            upstream = Path(scratch) / "herdr-core"
            upstream.write_bytes(tar.extractfile(member).read())
        # Upstream's entitlements, cut down to the reviewed set.
        asked = run("codesign", "-d", "--entitlements", "-", "--xml", str(upstream))
        signed = reviewed_entitlements(root, plistlib.loads(asked.encode()) if asked.strip() else {})
        entitlements = Path(scratch) / "entitlements.plist"
        entitlements.write_bytes(plistlib.dumps(signed))
        data = bytearray(upstream.read_bytes())
        plist = rewrite(data)
        Path(out).write_bytes(data)
        Path(out).chmod(0o755)
        # `-` (ad-hoc, no timestamp) only to check this script; never ship it.
        stamp = [] if identity == "-" else ["--timestamp"]
        sign = ["codesign", "--force", "--sign", identity, "--identifier", IDENTIFIER,
                "--options", "runtime", *stamp, "--entitlements", str(entitlements)]
        if keychain:
            sign += ["--keychain", keychain]
        subprocess.run(sign + [out], check=True)
    subprocess.run(["codesign", "--verify", "--strict", out], check=True)
    carried = run("codesign", "-d", "--entitlements", "-", "--xml", out)
    if (plistlib.loads(carried.encode()) if carried.strip() else {}) != signed:
        raise SystemExit(f"{out} carries other entitlements than the reviewed set")
    details = subprocess.run(["codesign", "-dv", out], capture_output=True, text=True).stderr
    if f"Identifier={IDENTIFIER}" not in details:
        raise SystemExit(f"{out} is not signed as {IDENTIFIER}:\n{details}")
    print(f"{out}: {plist['CFBundleDisplayName']} ({IDENTIFIER}), herdr-core {version}")
    print("\n".join(l for l in details.splitlines() if l.startswith(("Identifier", "TeamIdentifier", "Authority=Developer"))))


if __name__ == "__main__":
    main()
