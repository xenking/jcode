"""Cold selection changes launch channels, not the already-running owner."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('cold', Path(__file__).with_name('select-rollout-on-cold-start.py'))
cold = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cold)


class ColdSelection(unittest.TestCase):
    def test_live_owner_survives_and_next_start_uses_new_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            old, new, desk = 'a'*40, 'b'*40, 'c'*40
            builds = home/'builds'
            (home/'rollout').mkdir()
            (home/'rollout-acceptance').mkdir()
            def executable(path, sha):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f'#!/bin/sh\nif [ "$1" = serve ]; then exec sleep 120; fi\necho \'{{"git_hash":"{sha}"}}\'\n')
                path.chmod(0o755)
            original = builds/'versions'/old[:9]/'jcode'
            executable(original, old)
            candidate = home/'candidate'
            executable(candidate, new)
            for ch in ['current','shared-server']:
                (builds/ch).mkdir()
                (builds/ch/'jcode').symlink_to(original)
                (builds/(ch+'-version')).write_text(old[:9])
            shared = builds/'shared-server/jcode'
            process = subprocess.Popen([shared, 'serve'])
            try:
                flows = dict.fromkeys('send queue_while_busy btw ask_answer image_paste transcript_scroll restart_restore'.split(), 'PASS')
                receipt = home/'rollout-acceptance'/f'{new}-{desk}.json'
                receipt.write_text(json.dumps(dict(schema=1, pair=dict(cli=new,desktop=desk), result='PASS',flows={})))
                with self.assertRaises(ValueError): cold.select(home,candidate,new,desk)
                self.assertEqual(cold.sha(shared),old)
                receipt.write_text(json.dumps(dict(schema=1,pair=dict(cli=new,desktop=desk),result='PASS',flows=flows)))
                journal = home/'rollout/journal.json'
                journal.write_text('{"phase":"waiting"}')
                with self.assertRaises(RuntimeError): cold.select(home,candidate,new,desk)
                self.assertEqual(cold.sha(shared),old)
                journal.write_text('{"phase":"completed"}')
                cold.select(home,candidate,new,desk)
                cold.select(home,candidate,new,desk)
                self.assertIsNone(process.poll())
                self.assertEqual(cold.sha(shared),new)
                self.assertEqual(cold.sha(builds/'current/jcode'),new)
                self.assertEqual(cold.sha(original),old)
            finally:
                process.terminate();process.wait(timeout=5)


if __name__ == '__main__': unittest.main()
