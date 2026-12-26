#!/usr/bin/env python3
"""Check that a Backtracking release carries every signed update file before publishing.

Reads a local folder or a GitHub Release (drafts included). It never changes either.
Exit status: 0 all checks passed, 1 the release is wrong, 2 the check could not run.
"""

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

from sign_backtracking_update import ED25519_SPKI_PREFIX, PLATFORMS, VERSION, check_artifact


# Platforms that must ship. Any other platform in PLATFORMS is optional, but once one of
# its update files is present all three must be.
REQUIRED = ("windows-x64", "macos-arm64")
# The desktop updaters refuse larger manifests (MAX_MANIFEST in update_protocol.rs).
MAX_MANIFEST = 8 * 1024
MANIFEST_FIELDS = ("version", "platform", "artifact", "size", "sha256")
DEFAULT_KEY = Path(__file__).resolve().parent.parent / "desktop" / "update-public-key.hex"
DEFAULT_REPO = "kekekewww/Backtracking"


def update_names(platform: str) -> tuple[str, str, str]:
    """Payload, manifest and detached signature names for one platform."""
    base = f"Backtracking-update-{platform}"
    return base + PLATFORMS[platform][0], base + ".json", base + ".json.sig"


def load_public_key(path: Path) -> bytes:
    text = path.read_text(encoding="utf-8").strip()
    if not re.fullmatch(r"[0-9a-f]{64}", text):
        raise ValueError(f"{path} must hold 64 lowercase hexadecimal characters.")
    return bytes.fromhex(text)


def verify_signature(key: bytes, manifest: Path, signature: Path) -> str | None:
    """Return why the detached signature is not valid, or None when it is."""
    if signature.stat().st_size != 64:
        return f"{signature.name} is not a 64-byte Ed25519 signature"
    with tempfile.TemporaryDirectory(prefix="backtracking-check-") as temp:
        der = Path(temp) / "public.der"
        der.write_bytes(ED25519_SPKI_PREFIX + key)
        result = subprocess.run(
            ["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
             "-inkey", str(der), "-in", str(manifest), "-sigfile", str(signature)],
            capture_output=True, text=True,
        )
    if result.returncode == 0:
        return None
    output = (result.stdout + result.stderr).strip()
    if "Signature Verification Failure" in output:
        return f"{signature.name} does not verify {manifest.name} with the public key"
    # Anything else means this openssl cannot check Ed25519, not that the release is wrong.
    detail = output.splitlines()[0] if output else "no output"
    raise ValueError(f"openssl could not verify signatures (OpenSSL 3 or newer is needed): {detail}")


def unique_object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    keys = [key for key, _ in pairs]
    if len(keys) != len(set(keys)):
        raise ValueError("a field appears twice")
    return dict(pairs)


def check_manifest(path: Path, platform: str, version: str, payload: Path | None) -> list[str]:
    """Compare one manifest with the requested version and the payload beside it."""
    if path.stat().st_size > MAX_MANIFEST:
        return [f"{path.name} is larger than {MAX_MANIFEST} bytes"]
    try:
        manifest = json.loads(path.read_bytes().decode("utf-8"), object_pairs_hook=unique_object)
    except (ValueError, RecursionError) as error:
        return [f"{path.name} is not valid JSON: {error}"]
    if not isinstance(manifest, dict) or set(manifest) != set(MANIFEST_FIELDS):
        return [f"{path.name} must have exactly these fields: {', '.join(MANIFEST_FIELDS)}"]

    expected = {"version": version, "platform": platform, "artifact": update_names(platform)[0]}
    if payload is not None:
        with payload.open("rb") as stream:
            expected["sha256"] = hashlib.file_digest(stream, "sha256").hexdigest()
        expected["size"] = payload.stat().st_size
    problems = []
    for field, value in expected.items():
        found = manifest[field]
        # type() keeps true or 1.0 from passing as an integer size.
        if type(found) is not type(value) or found != value:
            # A size or hash mismatch may be the payload's fault, so name both files.
            subject = f"{payload.name} does not match {path.name}: " if field in ("size", "sha256") else ""
            problems.append(f"{subject}{path.name} has {field} {json.dumps(found)}, expected {json.dumps(value)}")
    return problems


def check_platform(folder: Path, platform: str, version: str, key: bytes) -> list[str]:
    problems = []
    usable = {}
    for name in update_names(platform):
        path = folder / name
        if not path.is_file():
            problems.append(f"missing {name}")
        elif path.stat().st_size == 0:
            problems.append(f"empty file {name}")
        else:
            usable[name] = path

    payload_name, manifest_name, signature_name = update_names(platform)
    payload = usable.get(payload_name)
    manifest = usable.get(manifest_name)
    signature = usable.get(signature_name)
    if payload is not None:
        suffix, limit = PLATFORMS[platform]
        if payload.stat().st_size > limit:
            problems.append(f"{payload_name} is larger than the updater accepts ({limit} bytes)")
        try:
            check_artifact(payload, suffix)
        except ValueError as error:
            problems.append(f"{payload_name}: {error}")
    if manifest is not None:
        problems += check_manifest(manifest, platform, version, payload)
        if signature is not None:
            problem = verify_signature(key, manifest, signature)
            if problem:
                problems.append(problem)
    return problems


def check_folder(folder: Path, version: str, key: bytes) -> int:
    """Print one result per platform and return the number of problems."""
    total = 0
    for platform in PLATFORMS:
        if platform not in REQUIRED and not any((folder / name).exists() for name in update_names(platform)):
            print(f"SKIP {platform}: not released (none of its update files are present)")
            continue
        problems = check_platform(folder, platform, version, key)
        for problem in problems:
            print(f"FAIL {platform}: {problem}")
        if not problems:
            print(f"OK   {platform}: payload, manifest and signature match")
        total += len(problems)
    return total


def gh(*arguments: str, **options) -> subprocess.CompletedProcess:
    """Run a read-only GitHub API request through the signed-in gh command."""
    return subprocess.run(["gh", "api", "--method", "GET", *arguments], check=True, **options)


def download_release(repo: str, version: str, folder: Path) -> list[str]:
    """Copy the update files of the release or draft tagged vX.Y.Z into folder."""
    tag = f"v{version}"
    # The by-tag endpoint hides drafts, so read the release list.
    listing = gh(
        "--paginate", f"repos/{repo}/releases?per_page=100",
        "--jq", f'.[] | select(.tag_name == "{tag}") | @json',
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ).stdout
    releases = [json.loads(line) for line in listing.splitlines() if line]
    if not releases:
        return [f"no release or draft tagged {tag} in {repo} (drafts need write access)"]
    if len(releases) > 1:
        return [f"{len(releases)} releases or drafts are tagged {tag}; keep only one"]

    release = releases[0]
    print(f"Release {tag}: {'draft' if release['draft'] else 'published'}")
    wanted = {name for platform in PLATFORMS for name in update_names(platform)}
    problems = []
    for asset in release["assets"]:
        name = asset["name"]
        if name not in wanted:
            continue
        if asset["state"] != "uploaded":
            problems.append(f"{name} did not finish uploading (state {asset['state']})")
            continue
        with (folder / name).open("wb") as stream:
            gh(
                "-H", "Accept: application/octet-stream",
                f"repos/{repo}/releases/assets/{int(asset['id'])}",
                stdout=stream, stderr=subprocess.PIPE,
            )
        if (folder / name).stat().st_size != asset["size"]:
            problems.append(f"{name} downloaded incompletely")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("version", help="Release version, X.Y.Z or vX.Y.Z.")
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--dir", type=Path, help="Check the update files in a local folder.")
    source.add_argument("--github", action="store_true", help="Check the GitHub Release or draft (read only).")
    parser.add_argument("--repo", default=DEFAULT_REPO, help=f"owner/name for --github (default {DEFAULT_REPO}).")
    parser.add_argument("--public-key", type=Path, default=DEFAULT_KEY,
                        help="File holding the hexadecimal public key (default desktop/update-public-key.hex).")
    args = parser.parse_args()

    version = args.version.removeprefix("v")
    if not VERSION.fullmatch(version):
        parser.error("The version must use the stable X.Y.Z format.")
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", args.repo):
        parser.error("--repo must be owner/name.")
    try:
        key = load_public_key(args.public_key)
        if args.dir is not None:
            if not args.dir.is_dir():
                raise ValueError(f"{args.dir} is not a folder.")
            print(f"Checking v{version} in {args.dir}")
            total = check_folder(args.dir, version, key)
        else:
            print(f"Checking v{version} on GitHub {args.repo}")
            with tempfile.TemporaryDirectory(prefix="backtracking-release-") as temp:
                problems = download_release(args.repo, version, Path(temp))
                for problem in problems:
                    print(f"FAIL release: {problem}")
                total = len(problems) + check_folder(Path(temp), version, key)
    except subprocess.CalledProcessError as error:
        detail = error.stderr.decode(errors="replace") if isinstance(error.stderr, bytes) else error.stderr
        print(f"ERROR: could not read GitHub: {(detail or str(error)).strip()}", file=sys.stderr)
        return 2
    except (OSError, ValueError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 2

    if total:
        print(f"FAILED: {total} problem(s). Do not publish v{version}.")
        return 1
    print(f"PASSED: the update files for v{version} are complete and match.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
