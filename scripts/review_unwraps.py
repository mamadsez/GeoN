#!/usr/bin/env python3
"""Report `.unwrap()` calls outside `#[cfg(test)]` modules.

The workspace denies `clippy::unwrap_used` in non-test code (see clippy.toml), but
that lint only runs in CI. This script gives the same signal offline, where the
dependency-bearing crates cannot be compiled.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def strip_test_modules(src: str) -> str:
    """Remove `#[cfg(test)] mod tests { ... }` blocks by brace counting."""
    out, i = [], 0
    for m in re.finditer(r"#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+\w+\s*\{", src):
        out.append(src[i:m.start()])
        depth, j = 1, m.end()
        while j < len(src) and depth:
            if src[j] == "{":
                depth += 1
            elif src[j] == "}":
                depth -= 1
            j += 1
        i = j
    out.append(src[i:])
    return "".join(out)


def main() -> int:
    hits = 0
    for path in sorted(ROOT.glob("crates/*/src/**/*.rs")):
        body = strip_test_modules(path.read_text())
        for n, line in enumerate(body.splitlines(), 1):
            # `.expect(` also matches this workspace's own parser method
            # (`p.expect(b'(')`); only flag a receiver that is a std container.
            std_receiver = re.search(
                r"\.(?:unwrap\(\)|(?:as_ref\(\)\.)?expect\()", line
            ) and not re.search(r"\b(?:self|p)\.expect\(", line)
            if std_receiver:
                rel = path.relative_to(ROOT)
                print(f"{rel}:{n}: {line.strip()}")
                hits += 1
    print(f"\n{hits} unwrap/expect call(s) outside tests", file=sys.stderr)
    return 1 if hits else 0


if __name__ == "__main__":
    sys.exit(main())
