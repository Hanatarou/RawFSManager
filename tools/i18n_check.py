#!/usr/bin/env python3
"""Checks lang/<tag>.toml against lang/en-US.toml: same keys, same {n} holes,
same control marks and line breaks, no value left identical to English where
it holds words (reported, not fatal)."""
import re, sys
from pathlib import Path

def unescape(e):
    return chr(int(e[1:], 16)) if e[0] == "u" else {"n": "\n"}.get(e, e)

def load(path):
    """The loader of src/lang.rs: `[section]`, `key = "value"`, escapes \\n \\" \\\\."""
    out, section = {}, ""
    for raw in open(path, encoding="utf-8").read().splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
            continue
        if "=" not in line:
            continue
        k, v = line.split("=", 1)
        v = v.strip()
        if len(v) >= 2 and v[0] == '"' and v[-1] == '"':
            v = v[1:-1]
        v = re.sub(r'\\(u[0-9a-fA-F]{4}|n|"|\\)', lambda m: unescape(m.group(1)), v)
        out[f"{section}.{k.strip()}" if section else k.strip()] = v
    return out

def sig(v):
    return (sorted(re.findall(r"\{\d*\}|\{[a-z_]+\}", v)), v.count("\x01"), v.count("\n"))

LANG = Path(__file__).resolve().parent.parent / "lang"

def main(tags):
    base = load(LANG / "en-US.toml")
    bad = 0
    for tag in tags:
        cur = load(LANG / f"{tag}.toml")
        miss = sorted(set(base) - set(cur)); extra = sorted(set(cur) - set(base))
        diff = [k for k in base if k in cur and sig(base[k]) != sig(cur[k])]
        same = [k for k in base if k in cur and cur[k] == base[k] and re.search(r"[A-Za-z]{4,} [A-Za-z]{3,}", base[k])]
        print(f"{tag}: keys {len(cur)}/{len(base)} missing {len(miss)} extra {len(extra)} holes/marks/newlines differ {len(diff)} untranslated-looking {len(same)}")
        for name, lst in (("missing", miss), ("extra", extra), ("differ", diff), ("untranslated", same)):
            for k in lst[:8]:
                print(f"   {name}: {k}")
        if miss or extra or diff or len(same) > 40:
            bad += 1
    sys.exit(1 if bad else 0)

main(sys.argv[1:])
