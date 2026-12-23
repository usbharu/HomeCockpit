#!/usr/bin/env python3
"""Render changed SolidCraft designs at the PR merge base and head."""

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import subprocess
import tarfile
import tempfile
import time


DESIGN_SUFFIXES = {".solidcraft", ".sc"}
VIEW = "iso"
IMAGE_WIDTH = 1280
IMAGE_HEIGHT = 960
MAX_DESIGNS = 20
RENDER_TIMEOUT_SECONDS = 180
RENDER_BUDGET_SECONDS = 20 * 60


def git(*args):
    return subprocess.check_output(["git", *args])


def paths(data):
    return {item.decode("utf-8") for item in data.split(b"\0") if item}


def select_designs(changed, before, after):
    """Select the SolidCraft designs changed by the PR, with both versions marked."""
    selected = sorted(
        p for p in changed if PurePosixPath(p).suffix.lower() in DESIGN_SUFFIXES
    )
    return [
        {
            "source": p,
            "status": (
                "added" if p not in before else "deleted" if p not in after else "modified"
            ),
            "before": p in before,
            "after": p in after,
            "images": {"before": {}, "after": {}},
            "renderer": {"before": None, "after": None},
            "errors": {},
        }
        for p in selected
    ]


def limit_designs(entries):
    """Cap one run so a huge PR cannot exhaust the runner or the comment payload."""
    return entries[:MAX_DESIGNS], [entry["source"] for entry in entries[MAX_DESIGNS:]]


def plan(base, head):
    # Use the PR merge base, so unrelated changes on master are not shown as edits.
    base = git("merge-base", base, head).decode().strip()
    before = paths(git("ls-tree", "-r", "--name-only", "-z", base))
    after = paths(git("ls-tree", "-r", "--name-only", "-z", head))
    # Treat renames as a deletion and an addition so both versions remain visible.
    changed = paths(git("diff", "--no-renames", "--name-only", "-z", base, head))
    entries, skipped = limit_designs(select_designs(changed, before, after))
    return {"base": base, "head": head, "entries": entries, "skipped": skipped}


def validate_tar_members(contents, destination):
    """Validate members before an unfiltered extractall on Python < 3.12."""
    root = destination.resolve()
    for member in contents.getmembers():
        name = member.name
        if (
            not name
            or name in {".", ".."}
            or name.startswith(("/", "\\"))
            or (len(name) > 1 and name[1] == ":")
            or "\\" in name
        ):
            raise tarfile.TarError(f"Unsafe archive member path: {name!r}")
        parts = PurePosixPath(name).parts
        if not parts or ".." in parts:
            raise tarfile.TarError(f"Unsafe archive member path: {name!r}")
        if member.issym() or member.islnk():
            raise tarfile.TarError(f"Archive links are not allowed: {name!r}")
        if not (member.isfile() or member.isdir()):
            raise tarfile.TarError(f"Unsupported archive member type: {name!r}")
        try:
            (destination / name).resolve().relative_to(root)
        except ValueError as error:
            raise tarfile.TarError(f"Archive member escapes destination: {name!r}") from error


def extract_archive(contents, destination):
    if hasattr(tarfile, "data_filter"):
        contents.extractall(destination, filter="data")
        return
    # Python < 3.12 has no extraction filter, so validate every member first.
    validate_tar_members(contents, destination)
    contents.extractall(destination)


def snapshot_revision(revision, destination):
    destination.mkdir()
    with tempfile.TemporaryFile() as archive:
        subprocess.run(["git", "archive", revision], stdout=archive, check=True)
        archive.seek(0)
        with tarfile.open(fileobj=archive) as contents:
            extract_archive(contents, destination)


def image_name(source, side, label=VIEW):
    # Full-path hash prevents collisions between identically named designs.
    identifier = hashlib.sha256(source.encode()).hexdigest()[:20]
    view = hashlib.sha256(label.encode()).hexdigest()[:12]
    return f"{identifier}-{side}-{view}.png"


def render(entry, side, workspace, output, cli):
    source = entry["source"]
    design = workspace / source
    if not design.is_file():
        raise RuntimeError(f"{source} is missing from the {side} revision")
    target = output / image_name(source, side)
    completed = subprocess.run(
        [
            cli, "snapshot", "--in", str(design), "--out", str(target),
            "--view", VIEW, "--no-grid", "--no-axes", "--quality", "normal",
            "--width", str(IMAGE_WIDTH), "--height", str(IMAGE_HEIGHT),
        ],
        capture_output=True,
        text=True,
        timeout=RENDER_TIMEOUT_SECONDS,
        check=False,
    )
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout).strip()[-2000:]
        raise RuntimeError(f"solidcraft-cli exited {completed.returncode}: {detail}")
    if not target.is_file():
        raise RuntimeError("solidcraft-cli did not write a PNG")
    renderer = "unknown"
    try:
        reply = json.loads(completed.stdout)
        if isinstance(reply, dict) and isinstance(reply.get("renderer"), str):
            renderer = reply["renderer"]
    except json.JSONDecodeError:
        pass
    entry["images"][side][VIEW] = target.name
    entry["renderer"][side] = renderer


def save(manifest, output):
    (output / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base")
    parser.add_argument("--head")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--cli", default="solidcraft-cli")
    parser.add_argument("--plan-only", action="store_true")
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    if args.plan_only:
        if not args.base or not args.head:
            parser.error("--plan-only requires --base and --head")
        save(plan(args.base, args.head), output)
        return

    manifest = json.loads((output / "manifest.json").read_text(encoding="utf-8"))
    failed = False
    deadline = time.monotonic() + RENDER_BUDGET_SECONDS
    with tempfile.TemporaryDirectory(prefix="solidcraft-preview-") as temporary:
        for side, revision in (("before", manifest["base"]), ("after", manifest["head"])):
            entries = [entry for entry in manifest["entries"] if entry[side]]
            if not entries:
                continue
            workspace = Path(temporary) / side
            try:
                snapshot_revision(revision, workspace)
            except (subprocess.SubprocessError, OSError, tarfile.TarError) as error:
                for entry in entries:
                    entry["errors"][side] = f"cannot extract the {side} revision: {error}"
                failed = True
                save(manifest, output)
                continue
            for entry in entries:
                if time.monotonic() > deadline:
                    entry["errors"][side] = "render budget exceeded"
                    failed = True
                    save(manifest, output)
                    continue
                try:
                    render(entry, side, workspace, output, args.cli)
                except (subprocess.SubprocessError, OSError, RuntimeError) as error:
                    # Publish the successful images even if one version fails to render.
                    entry["errors"][side] = str(error)
                    failed = True
                save(manifest, output)
    if failed:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
