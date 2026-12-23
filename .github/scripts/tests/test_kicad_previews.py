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
    "previews", Path(__file__).resolve().parents[1] / "render-kicad-previews.py",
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
    def setUp(self):
        self.board = "pcb/button/button.kicad_pcb"
        self.sch = "pcb/button/button.kicad_sch"
        self.main = "pcb/main/main.kicad_sch"
        self.files = {self.board, self.sch}

    def test_new_schematic_only_project_without_ci_registration(self):
        entries = previews.select_designs({self.main}, self.files, self.files | {self.main})
        self.assertEqual([(e["source"], e["status"]) for e in entries], [(self.main, "added")])
        self.assertFalse(entries[0]["before"])
        self.assertTrue(entries[0]["after"])

    def test_upper_panel_main_board_schematic_only_added(self):
        path = "upper_panel_ddi/pcb/main_board/upper_panel_ddi_main_board.kicad_sch"
        entries = previews.select_designs({path}, set(), {path})
        self.assertEqual([(e["source"], e["status"]) for e in entries], [(path, "added")])

    def test_project_configuration_renders_both_board_and_schematic(self):
        entries = previews.select_designs({"pcb/button/button.kicad_pro"}, self.files, self.files)
        self.assertEqual({e["source"] for e in entries}, self.files)
        self.assertEqual({e["status"] for e in entries}, {"related"})

    def test_shared_library_renders_every_project(self):
        for changed in ["HomeCockpit.kicad_sym", "Library.pretty/switch.kicad_mod", "pcb/main/sym-lib-table"]:
            entries = previews.select_designs({changed}, self.files, self.files | {self.main})
            self.assertEqual({e["source"] for e in entries}, self.files | {self.main})

    def test_deleted_and_renamed_designs_keep_before_image(self):
        renamed = "pcb/new name/button.kicad_pcb"
        entries = previews.select_designs({self.board, renamed}, self.files, {self.sch, renamed})
        by_path = {e["source"]: e for e in entries}
        self.assertEqual(by_path[self.board]["status"], "deleted")
        self.assertTrue(by_path[self.board]["before"])
        self.assertFalse(by_path[self.board]["after"])
        self.assertEqual(by_path[renamed]["status"], "added")

    def test_child_sheet_renders_parent_schematic(self):
        child = "pcb/button/sheets/connectors.kicad_sch"
        entries = previews.select_designs({child}, self.files | {child}, self.files | {child})
        self.assertEqual({e["source"] for e in entries}, self.files | {child})

    def test_other_projects_and_non_design_files_do_not_trigger_rendering(self):
        self.assertEqual(previews.select_designs({"manager/src/app.tsx"}, self.files, self.files), [])
        self.assertEqual(previews.select_designs({"pcb/button/button.kicad_prl"}, self.files, self.files), [])

    def test_design_cap_reports_skipped_paths(self):
        changed = {f"pcb/{index:02d}.kicad_sch" for index in range(5)}
        entries = previews.select_designs(changed, set(), changed)
        with patch.object(previews, "MAX_DESIGNS", 2):
            selected, skipped = previews.limit_designs(entries)
        self.assertEqual([e["source"] for e in selected], ["pcb/00.kicad_sch", "pcb/01.kicad_sch"])
        self.assertEqual(skipped, ["pcb/02.kicad_sch", "pcb/03.kicad_sch", "pcb/04.kicad_sch"])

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
            name = "new board/new.kicad_sch"
            (repo / "new board").mkdir()
            (repo / name).write_text("new schematic")
            git("add", ".")
            git("commit", "-qm", "add schematic")
            head = git("rev-parse", "HEAD").decode().strip()
            git("checkout", "-q", "--detach", base)
            (repo / "unrelated.kicad_pcb").write_text("unrelated master change")
            git("add", ".")
            git("commit", "-qm", "master change")
            master = git("rev-parse", "HEAD").decode().strip()
            with patch.object(previews, "git", git):
                plan = previews.plan(master, head)
            self.assertEqual(plan["base"], base)
            self.assertEqual([(e["source"], e["status"]) for e in plan["entries"]], [(name, "added")])


class RenderTests(unittest.TestCase):
    def test_failed_export_keeps_successful_images_and_records_failure(self):
        files = {"main.kicad_pcb", "main.kicad_sch"}
        manifest = {"base": "base", "head": "head", "entries": previews.select_designs(files, files, files)}
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            previews.save(manifest, output)
            def render(entry, side, workspace, output):
                if side == "before" and entry["source"].endswith(".kicad_pcb"):
                    raise subprocess.CalledProcessError(3, ["kicad-cli"])
                entry["images"][side]["view"] = f"{side}.png"
            with patch.object(sys, "argv", ["previews", "--output", str(output)]), \
                    patch.object(previews, "snapshot"), patch.object(previews, "render", side_effect=render):
                with self.assertRaises(SystemExit) as result:
                    previews.main()
            self.assertEqual(result.exception.code, 1)
            data = previews.json.loads((output / "manifest.json").read_text())
        self.assertIn("before", data["entries"][0]["errors"])
        self.assertEqual(data["entries"][0]["images"]["after"]["view"], "after.png")
        self.assertEqual(data["entries"][1]["images"]["before"]["view"], "before.png")

    def test_schematic_export_preserves_all_pages(self):
        entry = previews.select_designs({"main.kicad_sch"}, set(), {"main.kicad_sch"})[0]
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            def export(args, workspace, output, **kwargs):
                target = output / Path(args[args.index("--output") + 1]).name
                for page in ["main", "main-connectors"]:
                    (target / f"{page}.svg").write_text("<svg/>")
            with patch.object(previews, "run_kicad", side_effect=export), patch.object(previews.subprocess, "run"):
                previews.render(entry, "after", output, output)
        self.assertEqual(set(entry["images"]["after"]), {"sheet: main", "sheet: main-connectors"})

    def test_board_has_separate_front_and_mirrored_back(self):
        entry = previews.select_designs({"main.kicad_pcb"}, set(), {"main.kicad_pcb"})[0]
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            with patch.object(previews, "run_kicad") as export, patch.object(previews.subprocess, "run"):
                previews.render(entry, "after", output, output)
        self.assertEqual(set(entry["images"]["after"]), {"front", "back"})
        self.assertNotIn("--mirror", export.call_args_list[0].args[0])
        self.assertIn("--mirror", export.call_args_list[1].args[0])

    def run_snapshot_legacy(self, tar_bytes, expect_error=False):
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
                    previews.snapshot("HEAD", destination)
            else:
                previews.snapshot("HEAD", destination)
        return root, destination

    def test_snapshot_falls_back_when_filter_is_unavailable(self):
        payload = b"hello"
        tar_bytes = make_tar([(real_tarfile.TarInfo("nested/file.txt"), payload)])
        _, destination = self.run_snapshot_legacy(tar_bytes)
        self.assertEqual((destination / "nested" / "file.txt").read_bytes(), payload)

    def test_legacy_extraction_rejects_parent_traversal_before_extracting(self):
        tar_bytes = make_tar([
            (real_tarfile.TarInfo("safe.txt"), b"safe"),
            (real_tarfile.TarInfo("../escape.txt"), b"bad"),
        ])
        root, destination = self.run_snapshot_legacy(tar_bytes, expect_error=True)
        self.assertFalse((root / "escape.txt").exists())
        self.assertFalse((destination / "safe.txt").exists())

    def test_legacy_extraction_rejects_absolute_paths_and_links(self):
        outside = tempfile.TemporaryDirectory()
        self.addCleanup(outside.cleanup)
        absolute = Path(outside.name) / "absolute.txt"
        symlink = real_tarfile.TarInfo("link")
        symlink.type = real_tarfile.SYMTYPE
        symlink.linkname = "../escape"
        hardlink = real_tarfile.TarInfo("hard")
        hardlink.type = real_tarfile.LNKTYPE
        hardlink.linkname = "safe.txt"
        fifo = real_tarfile.TarInfo("fifo")
        fifo.type = real_tarfile.FIFOTYPE
        cases = [
            ("absolute path", [(real_tarfile.TarInfo(str(absolute)), b"bad")]),
            ("symlink", [(symlink, None)]),
            ("hardlink", [(hardlink, None)]),
            ("special file", [(fifo, None)]),
        ]
        for label, entries in cases:
            with self.subTest(label=label):
                root, destination = self.run_snapshot_legacy(make_tar(entries), expect_error=True)
                self.assertFalse(absolute.exists())
                self.assertFalse((root / "escape").exists())
                self.assertEqual(list(destination.iterdir()), [])

    def test_failed_snapshot_keeps_the_other_side(self):
        files = {"main.kicad_pcb", "main.kicad_sch"}
        manifest = {
            "base": "base", "head": "head", "skipped": [],
            "entries": previews.select_designs(files, files, files),
        }
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            previews.save(manifest, output)

            def snapshot(revision, destination):
                if revision == "base":
                    raise OSError("archive failed")
                destination.mkdir()

            def render(entry, side, workspace, output):
                entry["images"][side]["view"] = f"{side}.png"

            with patch.object(sys, "argv", ["previews", "--output", str(output)]), \
                    patch.object(previews, "snapshot", side_effect=snapshot), \
                    patch.object(previews, "render", side_effect=render):
                with self.assertRaises(SystemExit) as result:
                    previews.main()
            self.assertEqual(result.exception.code, 1)
            data = previews.json.loads((output / "manifest.json").read_text())
        for entry in data["entries"]:
            self.assertIn("archive failed", entry["errors"]["before"])
            self.assertEqual(entry["images"]["after"]["view"], "after.png")
            self.assertEqual(entry["images"]["before"], {})

    def test_render_budget_exceeded_records_errors_without_rendering(self):
        files = {"main.kicad_pcb"}
        manifest = {
            "base": "base", "head": "head", "skipped": [],
            "entries": previews.select_designs(files, files, files),
        }
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            previews.save(manifest, output)
            with patch.object(sys, "argv", ["previews", "--output", str(output)]), \
                    patch.object(previews, "RENDER_BUDGET_SECONDS", -1), \
                    patch.object(previews, "snapshot", side_effect=lambda *_: None), \
                    patch.object(previews, "render") as render:
                with self.assertRaises(SystemExit) as result:
                    previews.main()
            self.assertEqual(result.exception.code, 1)
            self.assertFalse(render.called)
            data = previews.json.loads((output / "manifest.json").read_text())
        for entry in data["entries"]:
            self.assertEqual(entry["errors"]["before"], "render budget exceeded")
            self.assertEqual(entry["errors"]["after"], "render budget exceeded")

    def test_run_kicad_sets_kicad10_and_project_dir_for_schematic(self):
        with patch.object(previews.subprocess, "run") as run:
            previews.run_kicad(
                ["sch", "export", "svg", "--output", "/renders/x/", "board.kicad_sch"],
                Path("/tmp/w"),
                Path("/tmp/o"),
                project_dir="upper_panel_ddi/pcb/main_board",
            )
        cmd = run.call_args[0][0]
        joined = " ".join(cmd)
        self.assertIn("KICAD10_SYMBOL_DIR=/usr/share/kicad/symbols", joined)
        self.assertIn("KIPRJMOD=/workspace/upper_panel_ddi/pcb/main_board", joined)
        self.assertIn("-w /workspace/upper_panel_ddi/pcb/main_board", joined)


if __name__ == "__main__":
    unittest.main()
