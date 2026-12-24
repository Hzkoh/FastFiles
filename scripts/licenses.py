"""Writes THIRD-PARTY-LICENSES.txt for all crates that end up in the exe.

Run it again after changing dependencies. It stops if a crate has a license that
is not in ALLOWED, or no license text.
"""
import json, pathlib, re, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
# One of these must be enough for each part of a license expression.
ALLOWED = {
    "MIT", "Apache-2.0", "Zlib", "BSD-2-Clause", "BSD-3-Clause", "ISC", "BSL-1.0", "0BSD",
    "Unicode-3.0", "Unlicense", "OFL-1.1", "Ubuntu-font-1.0",
}
# These crates do not contain their license. The texts are from their repositories.
EXTRA = {
    "accesskit": ["accesskit-MIT.txt", "accesskit-APACHE.txt", "accesskit-chromium.txt"],
    "clipboard-win": ["clipboard-win.txt"],
    "egui": ["egui-MIT.txt"],
    "profiling": ["profiling-MIT.txt"],
    "spirv": ["spirv-APACHE.txt"],
}
EXTRA |= {n: EXTRA["accesskit"] for n in ("accesskit_consumer", "accesskit_windows", "accesskit_winit")}
EXTRA |= {n: EXTRA["egui"] for n in (
    "ecolor", "eframe", "egui-wgpu", "egui-winit", "egui_glow", "egui_system_font_provider",
    "emath", "epaint", "epaint_default_fonts")}


def allowed(expression):
    expression = expression.replace("/", " OR ")
    parts = re.sub(r"[()]", "", expression).split(" AND ") if " AND " in expression else [expression]
    return all(any(o.strip() in ALLOWED for o in part.split(" OR ")) for part in parts)


def main():
    command = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "x86_64-pc-windows-msvc"]
    meta = json.loads(subprocess.run(command, cwd=ROOT, capture_output=True, check=True).stdout)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root, seen = meta["resolve"]["root"], set()
    todo = [root]
    while todo:
        node = todo.pop()
        if node not in seen:
            seen.add(node)
            # Without build tools and test helpers, which are not in the exe.
            todo += [d["pkg"] for d in nodes[node]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    seen.discard(root)

    crates, texts, problems = [], {}, []
    for p in sorted((packages[i] for i in seen), key=lambda p: (p["name"], p["version"])):
        name = f'{p["name"]} {p["version"]}'
        if not p["license"] or not allowed(p["license"]):
            problems.append(f'{name}: license {p["license"]}')
        folder = pathlib.Path(p["manifest_path"]).parent
        files = [f for f in sorted(folder.rglob("*")) if f.is_file() and (
            re.search(r"licen[sc]e|copying|copyright|notice", f.name, re.I) and f.suffix.lower() in ("", ".txt", ".md", ".mit", ".chromium")
            or f.parent.name == "fonts" and f.suffix == ".txt")]
        files += [ROOT / "licenses" / f for f in EXTRA.get(p["name"], [])]
        if not files:
            problems.append(f"{name}: no license text")
        crates.append(f'{name}  -  {p["license"]}  -  {p["repository"] or ""}'.rstrip(" -"))
        for file in files:
            text = "\n".join(l.rstrip() for l in file.read_text("utf-8", "replace").strip().splitlines())
            texts.setdefault(text, []).append(name)
    if problems:
        sys.exit("\n".join(problems))

    line = "=" * 78
    out = ["FastFiles contains the Rust standard library (MIT OR Apache-2.0,",
           "https://github.com/rust-lang/rust) and these crates:", "", *crates, ""]
    for text, users in texts.items():
        out += [line, "For: " + ", ".join(dict.fromkeys(users)), line, "", text, ""]
    (ROOT / "THIRD-PARTY-LICENSES.txt").write_text("\n".join(out), "utf-8", newline="\n")
    print(f"{len(crates)} crates, {len(texts)} different license texts, all allowed")


main()
