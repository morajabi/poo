#!/usr/bin/env python3
"""Checks app/Resources/Localizable.xcstrings: every language translates every live string, and
every translation keeps the source's placeholders (%@, %lld, ...), so nothing crashes or drops a
value at runtime. Exits 1 on a problem."""
import json, re, sys, pathlib

CATALOG = pathlib.Path(__file__).resolve().parent.parent / "app/Resources/Localizable.xcstrings"
LANGS = ["de", "es", "fr", "it", "ja", "ko", "pt-BR", "ru", "zh-Hans", "zh-Hant"]
SPEC = re.compile(r"%(?:(\d+)\$)?(?:#@\w+@|l{0,2}[dui@fsc]|%)")

def specs(s):
    out = [m.group(0) for m in SPEC.finditer(s)]
    return sorted(re.sub(r"%\d+\$", "%", x) for x in out if x != "%%")

def values(loc):
    if "stringUnit" in loc:
        yield loc["stringUnit"]["value"]
    for var in loc.get("variations", {}).values():
        for v in var.values():
            yield from values(v)

def main():
    strings = json.loads(CATALOG.read_text())["strings"]
    problems = []
    for key, entry in strings.items():
        if entry.get("extractionState") == "stale" or entry.get("shouldTranslate") is False:
            continue
        want = specs(key)
        locs = entry.get("localizations", {})
        for lang in LANGS:
            if lang not in locs:
                problems.append(f"{lang}: missing {key!r}")
                continue
            for v in values(locs[lang]):
                if specs(v) != want:
                    problems.append(f"{lang}: placeholders differ in {key!r} -> {v!r}")
    for p in problems:
        print(p)
    print(f"{len(strings)} strings, {len(LANGS)} languages, {len(problems)} problems")
    return 1 if problems else 0

if __name__ == "__main__":
    sys.exit(main())
