import importlib.util
import io
from pathlib import Path
import subprocess
import sys
import tarfile as real_tarfile
import tempfile
import types
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "previews", Path(__file__).resolve().parents[1] / "render-solidcraft-previews.py",
)
previews = importlib.util.module_from_spec(spec)
spec.loader.exec_module(previews)


def legacy_tarfile():
    """A tarfile-like module without the Python 3.12 data_filter attribute."""
    return types.SimpleNamespace(open=real_tarfile.open, TarError=real_tarfile.TarError)


def make_tar(entries):
    buffer = io.BytesIO()
    with real_tarfile.open(fileobj=buffer, mode="w") as archive:
        for info, payload in entries:
            if payload is None:
                archive.addfile(info)
            else:
                info.size = len(payload)
                archive.addfile(info, io.BytesIO(payload))
    return buffer.getvalue()


class SelectionTests(unittest.TestCase):
    def test_added_solidcraft_is_selected(self):
        path = "upper_panel_ufc/mechanical/UFC.solidcraft"
        entries = previews.select_designs({path}, set(), {path})
        self.assertEqual([(e["source"], e["status"]) for e in entries], [(path, "added")])
        self.assertFalse(entries[0]["before"])
        self.assertTrue(entries[0]["after"])

    def test_added_sc_is_selected_with_modified_design(self):
        changed = {"mechanical/panel.sc", "mechanical/base.solidcraft"}
        before = {"mechanical/base.solidcraft", "mechanical/untouched.sc"}
        after = before | changed
        entries = previews.select_designs(changed, before, after)
        self.assertEqual(
            [(e["source"], e["status"]) for e in entries],
            [("mechanical/base.solidcraft", "modified"), ("mechanical/panel.sc", "added")],
        )

    def test_only_changed_designs_are_selected(self):
        entries = previews.select_designs(
            {"mechanical/panel.sc"}, {"mechanical/panel.sc", "mechanical/other.sc"},
            {"mechanical/panel.sc", "mechanical/other.sc"},
        )
        self.assertEqual([e["source"] for e in entries], ["mechanical/panel.sc"])

    def test_non_design_files_do_not_trigger_rendering(self):
        self.assertEqual(previews.select_designs({"docs/panel.md", "manager/src/app.tsx"}, set(), set()), [])

    def test_deleted_and_renamed_designs_keep_before_side(self):
        old = "mechanical/old panel.solidcraft"
        new = "mechanical/new panel.solidcraft"
        entries = previews.select_designs({old, new}, {old}, {new})
        by_path = {e["source"]: e for e in entries}
        self.assertEqual(by_path[old]["status"], "deleted")
        self.assertTrue(by_path[old]["before"])
        self.assertFalse(by_path[old]["after"])
        self.assertEqual(by_path[new]["status"], "added")
        self.assertFalse(by_path[new]["before"])
        self.assertTrue(by_path[new]["after"])

    def test_design_cap_reports_skipped_paths(self):
        changed = {f"mechanical/{index:02d}.sc" for index in range(5)}
        entries = previews.select_designs(changed, set(), changed)
        with patch.object(previews, "MAX_DESIGNS", 2):
            selected, skipped = previews.limit_designs(entries)
        self.assertEqual([e["source"] for e in selected], ["mechanical/00.sc", "mechanical/01.sc"])
        self.assertEqual(skipped, ["mechanical/02.sc", "mechanical/03.sc", "mechanical/04.sc"])

    def test_image_names_are_stable_and_unique_per_source_and_side(self):
        first = previews.image_name("mechanical/a.solidcraft", "before")
        self.assertEqual(first, previews.image_name("mechanical/a.solidcraft", "before"))
        self.assertRegex(first, r"^[a-f0-9]{20}-before-[a-f0-9]{12}\.png$")
        self.assertNotEqual(first, previews.image_name("mechanical/b.solidcraft", "before"))
        self.assertNotEqual(first, previews.image_name("mechanical/a.solidcraft", "after"))

    def test_git_plan_uses_merge_base_and_handles_space_in_new_path(self):
        with tempfile.TemporaryDirectory() as temporary:
            repo = Path(temporary)
            def git(*args):
                return subprocess.check_output([
                    "git", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
                    "-C", str(repo), *args,
                ])
            git("init", "-q")
            git("config", "user.name", "Test")
            git("config", "user.email", "test@example.com")
            (repo / "README.md").write_text("base")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD").decode().strip()
            git("checkout", "-qb", "pr")
            name = "new panel/panel.solidcraft"
            (repo / "new panel").mkdir()
            (repo / name).write_bytes(b"design")
            git("add", ".")
            git("commit", "-qm", "add design")
            head = git("rev-parse", "HEAD").decode().strip()
            git("checkout", "-q", "--detach", base)
            (repo / "unrelated.sc").write_bytes(b"unrelated master change")
            git("add", ".")
            git("commit", "-qm", "master change")
            master = git("rev-parse", "HEAD").decode().strip()
            with patch.object(previews, "git", git):
                result = previews.plan(master, head)
        self.assertEqual(result["base"], base)
        self.assertEqual([(e["source"], e["status"]) for e in result["entries"]], [(name, "added")])
        self.assertEqual(result["skipped"], [])


class RenderTests(unittest.TestCase):
    def test_render_uses_a_fixed_iso_view_and_records_the_renderer(self):
        entry = previews.select_designs({"part.solidcraft"}, set(), {"part.solidcraft"})[0]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / "workspace"
            workspace.mkdir()
            (workspace / "part.solidcraft").write_bytes(b"design")
            output = root / "output"
            output.mkdir()
            def run(command, **kwargs):
                Path(command[command.index("--out") + 1]).write_bytes(b"\x89PNG")
                return subprocess.CompletedProcess(command, 0, '{"renderer": "gpu-software"}', "")
            with patch.object(previews.subprocess, "run", side_effect=run) as called:
                previews.render(entry, "after", workspace, output, "solidcraft-cli")
        command = called.call_args[0][0]
        self.assertEqual(command[:3], ["solidcraft-cli", "snapshot", "--in"])
        self.assertIn("--no-grid", command)
        self.assertIn("--no-axes", command)
        self.assertEqual(command[command.index("--view") + 1], "iso")
        self.assertEqual(command[command.index("--width") + 1], str(previews.IMAGE_WIDTH))
        self.assertRegex(entry["images"]["after"]["iso"], r"^[a-f0-9]{20}-after-[a-f0-9]{12}\.png$")
        self.assertEqual(entry["renderer"]["after"], "gpu-software")

    def test_render_reports_the_cli_error(self):
        entry = previews.select_designs({"part.sc"}, set(), {"part.sc"})[0]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / "workspace"
            workspace.mkdir()
            (workspace / "part.sc").write_text("design")
            with patch.object(previews.subprocess, "run") as run:
                run.return_value = subprocess.CompletedProcess([], 1, "", "unsupported design format")
                with self.assertRaises(RuntimeError) as error:
                    previews.render(entry, "after", workspace, root, "solidcraft-cli")
        self.assertIn("unsupported design format", str(error.exception))

    def test_render_requires_the_design_in_the_revision(self):
        entry = previews.select_designs({"missing.sc"}, set(), {"missing.sc"})[0]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaises(RuntimeError):
                previews.render(entry, "after", root, root, "solidcraft-cli")

    def run_snapshot_revision_legacy(self, tar_bytes, expect_error=False):
        def fake_run(command, stdout=None, check=False):
            self.assertEqual(command[:2], ["git", "archive"])
            stdout.write(tar_bytes)

        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        destination = root / "workspace"
        with patch.object(previews.subprocess, "run", side_effect=fake_run), \
                patch.object(previews, "tarfile", legacy_tarfile()):
            if expect_error:
                with self.assertRaises(real_tarfile.TarError):
                    previews.snapshot_revision("HEAD", destination)
            else:
                previews.snapshot_revision("HEAD", destination)
        return root, destination

    def test_snapshot_revision_falls_back_when_filter_is_unavailable(self):
        payload = b"design"
        tar_bytes = make_tar([(real_tarfile.TarInfo("mechanical/part.sc"), payload)])
        _, destination = self.run_snapshot_revision_legacy(tar_bytes)
        self.assertEqual((destination / "mechanical" / "part.sc").read_bytes(), payload)

    def test_snapshot_revision_rejects_unsafe_archive_members(self):
        outside = tempfile.TemporaryDirectory()
        self.addCleanup(outside.cleanup)
        absolute = Path(outside.name) / "absolute.sc"
        symlink = real_tarfile.TarInfo("link.sc")
        symlink.type = real_tarfile.SYMTYPE
        symlink.linkname = "../escape.sc"
        hardlink = real_tarfile.TarInfo("hard.sc")
        hardlink.type = real_tarfile.LNKTYPE
        hardlink.linkname = "safe.sc"
        fifo = real_tarfile.TarInfo("fifo.sc")
        fifo.type = real_tarfile.FIFOTYPE
        cases = [
            ("parent traversal", [
                (real_tarfile.TarInfo("safe.sc"), b"safe"),
                (real_tarfile.TarInfo("../escape.sc"), b"bad"),
            ]),
            ("absolute path", [(real_tarfile.TarInfo(str(absolute)), b"bad")]),
            ("symlink", [(symlink, None)]),
            ("hardlink", [(hardlink, None)]),
            ("special file", [(fifo, None)]),
        ]
        for label, entries in cases:
            with self.subTest(label=label):
                root, destination = self.run_snapshot_revision_legacy(
                    make_tar(entries), expect_error=True,
                )
                self.assertFalse((root / "escape.sc").exists())
                self.assertFalse(absolute.exists())
                self.assertEqual(list(destination.iterdir()), [])

    def test_failed_extraction_records_errors_without_rendering(self):
        entry = previews.select_designs({"a.sc"}, set(), {"a.sc"})[0]
        manifest = {"base": "base", "head": "head", "skipped": [], "entries": [entry]}
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            previews.save(manifest, output)
            with patch.object(sys, "argv", ["previews", "--output", str(output)]), \
                    patch.object(previews, "snapshot_revision", side_effect=OSError("archive failed")), \
                    patch.object(previews, "render") as render:
                with self.assertRaises(SystemExit) as result:
                    previews.main()
            self.assertEqual(result.exception.code, 1)
            self.assertFalse(render.called)
            data = previews.json.loads((output / "manifest.json").read_text())
        self.assertIn("archive failed", data["entries"][0]["errors"]["after"])

    def test_failed_render_keeps_successful_images_and_records_failure(self):
        files = {"a.solidcraft", "b.sc"}
        manifest = {
            "base": "base", "head": "head", "skipped": [],
            "entries": previews.select_designs(files, files, files),
        }
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            previews.save(manifest, output)
            def render(entry, side, workspace, output, cli):
                if side == "before" and entry["source"] == "a.solidcraft":
                    raise subprocess.CalledProcessError(3, ["solidcraft-cli"])
                entry["images"][side]["iso"] = f"{side}.png"
            with patch.object(sys, "argv", ["previews", "--output", str(output)]), \
                    patch.object(previews, "snapshot_revision"), \
                    patch.object(previews, "render", side_effect=render):
                with self.assertRaises(SystemExit) as result:
                    previews.main()
            self.assertEqual(result.exception.code, 1)
            data = previews.json.loads((output / "manifest.json").read_text())
        by_path = {entry["source"]: entry for entry in data["entries"]}
        self.assertIn("before", by_path["a.solidcraft"]["errors"])
        self.assertEqual(by_path["a.solidcraft"]["images"]["after"]["iso"], "after.png")
        self.assertEqual(by_path["b.sc"]["images"]["before"]["iso"], "before.png")
        self.assertEqual(by_path["b.sc"]["images"]["after"]["iso"], "after.png")


if __name__ == "__main__":
    unittest.main()
