"""Writes THIRD_PARTY.md: the license of every component built into Stuntstack.

Run after adding a dependency: python3 docs/licenses.py
Fails on a license that is not on the list below, so a restrictive one cannot slip in."""
import collections, json, pathlib, re, subprocess, sys

ALLOWED = {"MIT", "MIT-0", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0", "CC0-1.0", "BSL-1.0", "Unlicense", "CDLA-Permissive-2.0"}
# These two leave their license file out of the package. From https://github.com/Nugine/simd
SIMD = """MIT License

Copyright (c) 2021 Nugine

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""
root = pathlib.Path(__file__).parent.parent
run = lambda *a: subprocess.run(a, cwd=root, check=True, capture_output=True, text=True).stdout

# Only what ends up in the program on Linux: not tests, not build tools.
used = set()
for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"):
    used |= {tuple(l.split()[:2]) for l in run("cargo", "tree", "-e", "normal", "--prefix", "none", "--target", target, "--locked").splitlines() if l.strip()}
parts = []
for p in json.loads(run("cargo", "metadata", "--format-version", "1", "--locked"))["packages"]:
    if (p["name"], "v" + p["version"]) in used and p["name"] != "stuntstack":
        parts.append((p["name"], p["version"], p["license"].replace("/", " OR ").replace("  ", " "), p["repository"] or "", pathlib.Path(p["manifest_path"]).parent))
for name in ("react", "react-dom", "scheduler"):
    folder = root / "web/node_modules" / name
    p = json.loads((folder / "package.json").read_text())
    parts.append((name, p["version"], p["license"], "https://github.com/facebook/react", folder))

texts, bad = collections.defaultdict(list), []
for name, version, license, _, folder in parts:
    # One of the choices in every "OR" has to be allowed, and all sides of an "AND".
    if not all(any(l.strip("() ") in ALLOWED for l in side.split(" OR ")) for side in re.split(r"\) AND |AND \(| AND ", license)):
        bad.append(f"{name}: {license}")
    for f in sorted(folder.iterdir()):
        if f.is_file() and re.match(r"(?i)(licen[sc]e|copying|notice|copyright|unlicense)", f.name):
            texts[f.read_text(errors="replace").strip()].append(f"{name} {version}")
for name, version, *_ in parts:
    if name in ("base64-simd", "vsimd"):
        texts[SIMD].append(f"{name} {version}")
if bad:
    sys.exit("Licenses that need a look:\n" + "\n".join(bad))

out = ["# Third-party software", "", "Stuntstack's own code is under the [MIT license](LICENSE). The program also contains the components below, each under its own license. All of them allow commercial use. Made by `docs/licenses.py`.", "", "| Component | Version | License |", "|---|---|---|"]
out += [f"| {f'[{n}]({r})' if r else n} | {v} | {l} |" for n, v, l, r, _ in sorted(parts)]
out += ["", "## License texts", ""]
for text, names in sorted(texts.items(), key=lambda t: t[1]):
    out += [", ".join(sorted(set(names))), "", "````text", text, "````", ""]
(root / "THIRD_PARTY.md").write_text("\n".join(out))
missing = [n for n, v, *_ in parts if not any(f"{n} {v}" in x for x in texts.values())]
if missing:
    sys.exit("No license text for: " + ", ".join(missing))
print(len(parts), "components,", len(texts), "license texts")
