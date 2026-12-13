"""Verify the carried native crates and review diff against the pinned checkout."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tomllib

root = Path(__file__).resolve().parents[1]
upstream = Path(sys.argv[1])
vendor = root / "vendor/obscura-native"
names = {"obscura-js", "obscura-net", "obscura-render"}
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
patch_file = vendor / "changes.patch"
# Verify the carried review patch against the exact pinned checkout. Applying
# it to the temporary upstream clone and comparing the resulting tree is
# stronger than requiring one particular difflib hunk grouping.
check = subprocess.run(
    ["git", "apply", "--check", "--directory=crates", str(patch_file)],
    cwd=upstream, capture_output=True, text=True,
)
assert check.returncode == 0, f"native review patch does not apply:\n{check.stderr}"
subprocess.run(
    ["git", "apply", "--directory=crates", str(patch_file)],
    cwd=upstream, check=True, capture_output=True, text=True,
)
patched = {
    str(path.relative_to(upstream / "crates"))
    for name in names for path in (upstream / "crates" / name).rglob("*") if path.is_file()
}
assert patched == expected, "review patch changed native source inventory"
for relative in sorted(manifest):
    applied = (upstream / "crates" / relative).read_bytes()
    carried = (vendor / relative).read_bytes()
    assert applied == carried, f"review patch does not reproduce vendored file: {relative}"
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
print(f"verified {len(actual)} pinned native source files and applicable review patch")
