"""network.py without docker, a server or a delayed network: python3 -m unittest discover -s gates/bench -p test_network.py."""
import io
import json
from pathlib import Path
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import network

CLEANED_UP = [['logs', 'bench-database'], *[['rm', '-fv']] * 3]
OPTS = SimpleNamespace(scan_timeout=9, progress_every=.01, round_trips=3)


class NetworkTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.calls, self.added, self.on_sqlite = [], 0, False

    def docker(self, *args, timeout=None):
        """Stands in for docker: `tc` sets the delay that pgbench then sees, and both are noted."""
        if 'tc' in args:
            self.calls.append(args)
            self.added = int(args[-1].removesuffix('us')) if 'add' in args else 0
            return ''
        self.calls.append('pgbench')
        return '\n'.join(f'0 {i} {self.added + 50 + i} 0 1 1' for i in range(3))

    def measure(self, delay, docker=None):
        def scanned(image, testdata, d, summary, **how):
            self.calls.append(('scan', how.get('options'), how.get('database')))
            (Path(d) / 'scan/config').mkdir(parents=True)
            (Path(d) / 'scan/mem.csv').write_text('t,interference\n1,0.25\n2,0.75\n9,1\n')
            if self.on_sqlite:
                (Path(d) / 'scan/config/ferrofin.db').touch()
            how['during'](None, None).__enter__()
            return {'wall_s': 5}

        class Playing:
            def __init__(self, _api, _user, _every, found):
                found.update(ms=[1.0, 3.0], failed=1, span=(1, 2))

            def __enter__(self):
                return self

        def run(args, **_):
            self.calls.append(args[1:3] if args[0] == 'docker' else 'start')
            if args[0] != 'docker':
                Path(args[6]).write_text('172.17.0.9\n')
            return SimpleNamespace(stdout='postgres ferrofin gates\n')

        with patch.object(network.scan, 'docker', docker or self.docker), patch.object(network.scan, 'measure_scan', scanned), \
                patch.object(network, 'playing', Playing), patch.object(network.subprocess, 'run', run):
            return network.measure('image', 'testdata', str(self.root / 'run'), {}, delay, OPTS)

    def test_the_delay_is_set_proven_and_taken_away_in_the_databases_own_network(self):
        got = self.measure(.3)
        tc = lambda *args: ('run', '--rm', '--name', 'bench-tc', '--network', 'container:bench-database', '--cap-add', 'NET_ADMIN',
                            'ferrofin-bench-tc', 'tc', 'qdisc', *args)
        options = [f'FERROFIN_DATABASE_{o}' for o in ('BACKEND=postgres', 'HOST=172.17.0.9', 'USER=postgres', 'NAME=ferrofin', 'PASSWORD=gates')]
        self.assertEqual(self.calls, [
            'start', tc('add', 'dev', 'eth0', 'root', 'netem', 'delay', '600us'), 'pgbench',
            ('scan', [o for option in options for o in ('-e', option)], 'bench-database'), 'pgbench',
            tc('del', 'dev', 'eth0', 'root'), 'pgbench', *CLEANED_UP])
        self.assertEqual((got['round_trip_ms'], got['round_trip_after_ms'], got['round_trip_undelayed_ms']), (.651, .651, .051))
        self.assertEqual((got['wall_s'], got['interference']), (5, .5))
        self.assertEqual(got['progress'], {'reports': 2, 'failed': 1, 'max': 3.0, 'p50': 2.0, 'p95': 2.9, 'p99': 2.98})

    def test_no_delay_needs_no_tc_and_sqlite_no_database(self):
        self.assertEqual(self.measure(0.0)['round_trip_ms'], .051)
        self.assertEqual([c for c in self.calls if 'tc' in c], [])
        self.root = self.root / 'sqlite'
        self.calls.clear()
        self.assertNotIn('round_trip_ms', self.measure(None))
        self.assertEqual(self.calls, [('scan', None, None)])

    def test_a_delay_that_is_not_there_or_stays_fails_and_the_database_is_removed(self):
        def deaf(*args, timeout=None):  # a `tc` that does nothing
            return '' if 'tc' in args else '0 0 50 0 1 1\n' * 3
        with self.assertRaisesRegex(RuntimeError, r'took 0\.050 ms: the 1 ms each way are not there'):
            self.measure(1.0, deaf)
        self.assertEqual(self.calls, ['start', *CLEANED_UP])
        with self.assertRaisesRegex(RuntimeError, 'still takes 2.050 ms after the 1 ms each way were taken away'):
            network.check_undelayed([2.05] * 3, 1.0)

    def test_a_server_that_stayed_on_sqlite_fails_before_its_scan_is_timed(self):
        self.on_sqlite = True
        self.measure(None)
        self.root = self.root / 'postgres'
        with self.assertRaisesRegex(RuntimeError, 'runs on SQLite, not on PostgreSQL'):
            self.measure(0.0)

    def test_progress_reports_are_timed_from_when_they_were_due(self):
        enough, sent = threading.Event(), []

        class Player:
            def __init__(self, *_, **__):
                self.looked = 0

            def get(self, _path, **_query):
                self.looked += 1  # the scan adds its first film a little later
                return {'Items': [{'Id': 'film'}] if self.looked > 1 else []}

            def post(self, path, body):
                if self.looked == 2:
                    raise TimeoutError  # the film is started again
                sent.append((path, body['ItemId']))
                if len(sent) == 2:
                    threading.Event().wait(.05)  # the first report waits as long as five intervals
                if len(sent) == 3:
                    raise TimeoutError
                if len(sent) > 5:
                    enough.set()

        found = {'ms': [], 'failed': 0}
        with patch.object(network.seed, 'Api', Player):
            with network.playing(SimpleNamespace(token='t'), 'user', .01, found):
                self.assertTrue(enough.wait(5))
        self.assertEqual(sent[0], ('/Sessions/Playing', 'film'))
        self.assertEqual({s for s in sent[1:]}, {('/Sessions/Playing/Progress', 'film')})
        self.assertEqual((len(found['ms']), found['failed']), (len(sent) - 1, 1))
        self.assertGreaterEqual(found['ms'][0], 50)
        self.assertGreaterEqual(found['ms'][1], 40)  # due 10 ms after the first, sent once it was answered

    def test_the_first_report_follows_the_start_and_a_film_that_never_starts_is_an_error(self):
        def play(films, every):
            asked, found = threading.Event(), {'ms': [], 'failed': 0}

            def get(_path, **_query):
                if not films:
                    asked.set()
                return {'Items': films} if films is not None else time_out()

            def post(path, _body):
                if path.endswith('Progress'):
                    asked.set()

            def time_out():
                raise TimeoutError('no answer')

            with patch.object(network.seed, 'Api', lambda *_, **__: SimpleNamespace(get=get, post=post)):
                with network.playing(SimpleNamespace(token='t'), 'user', every, found):
                    self.assertTrue(asked.wait(5))
            return found['ms']

        self.assertEqual(len(play([{'Id': 'film'}], 60)), 1)
        with self.assertRaisesRegex(RuntimeError, 'before a film could be played'):
            play([], .01)
        with self.assertRaisesRegex(TimeoutError, 'no answer'):
            play(None, .01)

    def test_a_run_ends_with_a_second_scan_without_delay_and_says_how_far_the_two_lie_apart(self):
        seen, walls = [], iter((50, 80, 100, 160, 84))

        def measure(_image, _testdata, d, _summary, delay, _opts):
            seen.append((Path(d).name, delay))
            trip = {} if delay is None else {'round_trip_ms': 2 * delay + .05, 'round_trip_after_ms': 2 * delay + .06}
            return {'delay_ms': delay, 'wall_s': next(walls), 'peak_anon_mib': 300, 'interference': .01, 'image_id': 'sha256:1', **trip,
                    'progress': {'reports': 40, 'failed': 0, 'p50': 1, 'p95': 2, 'p99': 3, 'max': 4}}

        docker = lambda *args, **_: ''
        with patch.object(network, 'measure', measure), patch.object(network.scan, 'docker', docker), patch.object(network.signal, 'signal'), \
                patch.object(network.scan, 'preflight', return_value=({k: 10 for k, _ in network.scan.COUNTS}, .99)), \
                patch.object(network.subprocess, 'run') as build, patch('sys.stdout', new_callable=io.StringIO):
            network.main(['image', '--testdata', 'x', '--out', str(self.root / 'out'), '--delays', '1,0.3'])
        self.assertEqual(seen, [('1-sqlite', None), ('2-postgres-0ms', 0), ('3-postgres-0.3ms', .3), ('4-postgres-1ms', 1), ('5-postgres-0ms', 0)])
        self.assertIn('iproute2-tc', build.call_args.kwargs['input'])
        self.assertEqual(len(json.loads((self.root / 'out/network.json').read_text())['scans']), 5)
        page = (self.root / 'out/report.md').read_text()
        for expected in ('were scanned once, no delay once more', 'took 80.0 s to 84.0 s, 5.0 % apart', '| PostgreSQL | 1 ms | 2.050 / 2.060 ms | 160.0 s | 1.95× |',
                         '| SQLite | — | — | 50.0 s | 0.61× |'):
            self.assertIn(expected, page)

    def test_the_database_starts_through_the_gates_own_script(self):
        """The real gates/postgres.sh with a docker that only answers."""
        (self.root / 'docker').write_text('#!/usr/bin/env bash\necho "$*" >> "$CALLS"\n[ "$1" != inspect ] || echo 172.17.0.9\n')
        (self.root / 'docker').chmod(0o755)
        calls = self.root / 'calls'
        with patch.dict(network.os.environ, {'PATH': f"{self.root}:{network.os.environ['PATH']}", 'CALLS': str(calls)}):
            with network.database(str(self.root)) as (host, login):
                self.assertEqual((host, login), ('172.17.0.9', ['postgres', 'ferrofin', 'gates']))
        lines = calls.read_text().splitlines()
        self.assertRegex(lines[0], rf'^run -d --name bench-database .* {network.POSTGRES_IMAGE} -c huge_pages=off$')
        self.assertEqual(lines[-1], 'rm -fv bench-database')

    def test_bad_numbers_are_refused_before_docker(self):
        with patch.object(network.scan, 'docker', side_effect=AssertionError('docker touched')), patch('sys.stderr', new_callable=io.StringIO):
            for option in ('--delays=-1', '--repeats=0', '--round-trips=0', '--progress-every=0'):
                with self.subTest(option), self.assertRaises(SystemExit):
                    network.main(['image', option])


if __name__ == '__main__':
    unittest.main()
