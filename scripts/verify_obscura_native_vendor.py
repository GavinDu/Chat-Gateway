"""Verify the carried native crates and review diff against the pinned checkout."""
import difflib
import hashlib
import json
from pathlib import Path
import sys
import tomllib

root = Path(__file__).resolve().parents[1]
upstream = Path(sys.argv[1])
vendor = root / "vendor/obscura-native"
names = {"obscura-js", "obscura-net"}
manifest = json.loads((vendor / "UPSTREAM_SHA256.json").read_text())
actual = {
    str(path.relative_to(vendor))
    for name in names for path in (vendor / name).rglob("*") if path.is_file()
}
expected = {
    str(path.relative_to(upstream / "crates"))
    for name in names for path in (upstream / "crates" / name).rglob("*") if path.is_file()
}
assert actual == expected == set(manifest), "native source inventory differs"
patch = []
for relative in sorted(manifest):
    before = (upstream / "crates" / relative).read_bytes()
    after = (vendor / relative).read_bytes()
    assert hashlib.sha256(before).hexdigest() == manifest[relative], relative
    if before != after:
        patch.extend(difflib.unified_diff(
            before.decode().splitlines(True), after.decode().splitlines(True),
            fromfile="a/" + relative, tofile="b/" + relative))
expected_patch = "".join(patch)
actual_patch = (vendor / "changes.patch").read_text()
if expected_patch != actual_patch:
    sys.stderr.write("".join(difflib.unified_diff(
        expected_patch.splitlines(True), actual_patch.splitlines(True),
        fromfile="generated-review-patch", tofile="carried-review-patch")))
    raise AssertionError("native review patch differs")
config = tomllib.loads((root / "Cargo.toml").read_text())
revision = config["dependencies"]["obscura-core"]["rev"]
assert revision == "0e2ee76383b95a14e51203799c4abc6790d6c7df"
packaging = tomllib.loads((vendor / "Cargo.toml").read_text())
assert set(packaging["workspace"]["members"]) == names
for name in names:
    assert config["patch"]["https://github.com/h4ckf0r0day/obscura"][name]["path"] == f"vendor/obscura-native/{name}"
# The local workspace must resolve the same sibling crates as the pinned
# upstream build, with explicit versions so the wildcard ban remains enabled.
dependencies = packaging["workspace"]["dependencies"]
assert packaging["workspace"]["package"]["version"] == "0.1.0"
for name in ("obscura-dom", "obscura-net", "obscura-render"):
    entry = dependencies[name]
    assert entry["version"] == "=0.1.0", f"{name}: expected exact sibling version"
    if name in names:
        assert entry.get("path") == name and "git" not in entry, name
    else:
        assert entry["rev"] == revision and entry["git"] == "https://github.com/h4ckf0r0day/obscura"
        assert "path" not in entry, name
# Check the actual locked identities too: the two carried crates must resolve
# locally, and no duplicate git/registry version may silently replace them.
lock = tomllib.loads((root / "Cargo.lock").read_text())
for name in names | {"obscura-dom", "obscura-render"}:
    packages = [package for package in lock["package"] if package["name"] == name]
    assert len(packages) == 1 and packages[0]["version"] == "0.1.0", name
    if name in names:
        assert "source" not in packages[0], f"{name}: expected local patch"
    else:
        assert packages[0]["source"] == (
            f"git+https://github.com/h4ckf0r0day/obscura?rev={revision}#{revision}"
        ), name
assert (vendor / "LICENSE").read_bytes() == (upstream / "LICENSE").read_bytes()
print(f"verified {len(actual)} pinned native source files and exact review patch")
