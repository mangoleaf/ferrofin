"""Regression tests for synthetic coverage and the unchanged-scan write audit."""

from contextlib import closing, contextmanager
import copy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import posixpath
import shutil
import sqlite3
import sys
import tempfile
import threading
import unittest
from unittest.mock import MagicMock, patch
import uuid

sys.path.insert(0, str(Path(__file__).parents[1]))
from metadata import CheckError
from preservation import (FROM_ORACLE, GENERATIONS, MERGED_KEYS, ORACLE, PAGE_SIZE, RUNS_12_2_ROUTINES, UPGRADED_FROM_10,
                          UPGRADED_FROM_12_0, all_items, before_first_scan, comparable, held_to,
                          compare, expectation, normalize, run_matrix, seed_failures, seed_state, validate,
                          validate_oracle, validate_seed_state, same_artwork, verify_database)
from synthetic import VERSIONS, FRESH_INSTALL
import synthetic_fixture
from synthetic_fixture import USERS, drop_dangling_chain, seed_database, wait_for_live_members
from watch_history import orphaned_items
from unchanged_scan import TABLES, audit, assert_unchanged, check
from test_user_accounts import fixture as account_fixture


class AllItemsTest(unittest.TestCase):
    """The snapshot reads every item of a library, not the first PAGE_SIZE."""

    class Server:
        """GET /Items over `count` items, honouring startIndex and limit as Jellyfin does."""

        def __init__(self, count, total=None):
            self.rows = [{"Id": f"{index:032x}"} for index in range(count)]
            self.total = len(self.rows) if total is None else total
            self.requests = []

        def get(self, path, **query):
            self.requests.append(query)
            start, limit = query["startIndex"], query["limit"]
            return {"Items": self.rows[start:start + limit], "TotalRecordCount": self.total}

    def test_a_library_larger_than_a_page_is_read_whole_in_order(self):
        server = self.Server(PAGE_SIZE * 2 + 500)
        items = all_items(server, userId="u", recursive="true")
        self.assertEqual([row["Id"] for row in items], [row["Id"] for row in server.rows])
        self.assertEqual([request["startIndex"] for request in server.requests], [0, PAGE_SIZE, 2 * PAGE_SIZE])
        self.assertTrue(all(request["limit"] == PAGE_SIZE and request["userId"] == "u" for request in server.requests))

    def test_a_library_of_exactly_one_page_is_one_request(self):
        server = self.Server(PAGE_SIZE)
        self.assertEqual(len(all_items(server)), PAGE_SIZE)
        self.assertEqual(len(server.requests), 1)

    def test_an_empty_library_is_one_request_and_no_items(self):
        server = self.Server(0)
        self.assertEqual(all_items(server), [])
        self.assertEqual(len(server.requests), 1)

    def test_a_server_that_counts_more_than_it_serves_is_an_error_not_a_short_snapshot_or_a_loop(self):
        server = self.Server(3, total=10)
        with self.assertRaisesRegex(CheckError, "served 3 of the 10 items"):
            all_items(server)
        self.assertEqual(len(server.requests), 2)

    def test_a_response_with_no_count_fails_loudly_instead_of_stopping_after_one_page(self):
        class NoCount(self.Server):
            def get(self, path, **query):
                page = super().get(path, **query)
                del page["TotalRecordCount"]
                return page

        with self.assertRaises(KeyError):
            all_items(NoCount(PAGE_SIZE + 1))
        with self.assertRaises(KeyError):   # also when the first page is empty
            all_items(NoCount(0))

    def test_an_item_on_two_pages_is_an_error_not_a_quietly_shorter_snapshot(self):
        class Shifting(self.Server):
            def get(self, path, **query):
                page = super().get(path, **query)
                if query["startIndex"]:   # the order moved between requests: the last item came back again
                    page["Items"] = [self.rows[PAGE_SIZE - 1]] + page["Items"][:-1]
                return page

        with self.assertRaisesRegex(CheckError, "on two pages"):
            all_items(Shifting(PAGE_SIZE + 10))


class WriteAuditTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.db = Path(tmp.name) / 'test.db'
        with closing(sqlite3.connect(self.db)) as conn, conn:
            for table in TABLES:
                conn.execute(f'CREATE TABLE "{table}" (Id INTEGER, Type TEXT)')
                conn.execute(f'INSERT INTO "{table}" VALUES (1, "Movie")')

    def sql(self, statement):
        with closing(sqlite3.connect(self.db)) as conn, conn:
            conn.executescript(statement)

    def test_read_only_scan_passes(self):
        with audit(self.db) as conn:
            self.sql('SELECT * FROM BaseItems;')
            assert_unchanged(conn)

    def test_same_value_update_is_detected(self):
        with audit(self.db) as conn:
            self.sql('UPDATE BaseItems SET Type=Type;')
            with self.assertRaisesRegex(CheckError, 'BaseItems UPDATE=1'):
                assert_unchanged(conn)

    def test_identical_image_delete_and_reinsert_is_detected(self):
        with audit(self.db) as conn:
            self.sql('DELETE FROM BaseItemImageInfos; INSERT INTO BaseItemImageInfos VALUES (1,"Movie");')
            with self.assertRaisesRegex(CheckError, 'BaseItemImageInfos DELETE=1'):
                assert_unchanged(conn)

    def test_every_related_table_is_audited(self):
        for table in TABLES:
            with self.subTest(table=table), audit(self.db) as conn:
                self.sql(f'UPDATE "{table}" SET Type=Type;')
                with self.assertRaises(CheckError):
                    assert_unchanged(conn)

    def test_folder_bookkeeping_is_allowed(self):
        self.sql('UPDATE BaseItems SET Type="MediaBrowser.Controller.Entities.Folder";')
        with audit(self.db) as conn:
            self.sql('UPDATE BaseItems SET Id=Id;')
            assert_unchanged(conn)

    def test_audit_is_removed_after_failure(self):
        with self.assertRaisesRegex(RuntimeError, 'scan failed'):
            with audit(self.db):
                raise RuntimeError('scan failed')
        with closing(sqlite3.connect(self.db)) as conn:
            self.assertEqual(conn.execute("SELECT name FROM sqlite_master WHERE name LIKE 'AdoptionTest%'").fetchall(), [])

    def test_subtitle_request_is_detected_even_without_database_writes(self):
        class Api:
            scans = 0
            def call(self, *args, **kwargs):
                return f'ferrofin_metadata_provider_requests_total{{provider="opensubtitles",result="success"}} {self.scans}\n'.encode()
            def scan(self, *args, **kwargs):
                self.scans += 1
        with self.assertRaisesRegex(CheckError, 'provider requests'):
            check(Api(), self.db)

    def test_missing_metric_endpoint_fails(self):
        class Api:
            def call(self, *args, **kwargs):
                raise CheckError('metrics unavailable')
        with self.assertRaisesRegex(CheckError, 'metrics unavailable'):
            check(Api(), self.db)

    def test_new_subtitle_file_is_detected(self):
        class Api:
            def call(self, *args, **kwargs):
                return b'ferrofin_metadata_provider_requests_total{provider="opensubtitles",result="success"} 0\n'
            def scan(inner, *args, **kwargs):
                self.db.with_suffix('.srt').write_text('duplicate subtitle')
        with self.assertRaisesRegex(CheckError, 'duplicated subtitle files'):
            check(Api(), self.db, (self.db.parent,))

    def test_changed_subtitle_contents_are_detected(self):
        path = self.db.with_suffix('.srt')
        path.write_text('original')
        class Api:
            def call(self, *args, **kwargs):
                return b''
            def scan(self, *args, **kwargs):
                path.write_text('changed')
        with self.assertRaisesRegex(CheckError, 'changed or duplicated subtitle files'):
            check(Api(), self.db, (self.db.parent,))

    def test_broken_foreign_key_fails_integrity_gate(self):
        self.sql('CREATE TABLE Children(ParentId INTEGER REFERENCES BaseItems(rowid));')
        # Use a valid unique parent key and an intentionally dangling reference.
        self.sql('DROP TABLE Children; CREATE TABLE Parents(Id INTEGER PRIMARY KEY); '
                 'CREATE TABLE Children(ParentId INTEGER REFERENCES Parents(Id)); '
                 'INSERT INTO Children VALUES (99);')
        with self.assertRaisesRegex(CheckError, 'foreign-key'):
            verify_database(self.db)


class FixtureValidationTest(unittest.TestCase):
    def setUp(self):
        accounts_manifest, accounts = account_fixture()
        self.manifest = {**accounts_manifest, 'allowed_movie': 'allowed', 'rated_movie': 'rated', 'private_movie': 'private'}
        self.data = {
            'accounts': accounts,
            'visibility': {USERS[1]: ['allowed', 'rated', 'private'], USERS[2]: ['allowed']},
            'manual': {'LockData': True, 'LockedFields': ['Name']},
            'custom_artwork': {'size': [100, 150], 'rgb': [0, 255, 255]},
            'subtitles': {'movie': [('eng', True, 'subrip')]},
            'versions': ['one', 'two'], 'extras': ['extra'], 'collection': ['first', 'second'],
            'playlists': {'playlist': {'items': ['third', 'first', 'second'], 'shares': ['child']}},
            'relationships': {str(i): {'Type': kind, 'ParentIndexNumber': 2} for i, kind in enumerate(
                ['Audio'] * 6 + ['MusicAlbum'] * 2 + ['MusicArtist'] * 2)},
            'views': {name: {'resume': ['movie'], 'next_up': ['episode']} for name in USERS[1:]},
        }

    def test_complete_synthetic_fixture_passes(self):
        validate(self.data, self.manifest)

    def test_missing_restriction_cannot_silently_skip(self):
        self.data['visibility'][USERS[2]].append('rated')
        with self.assertRaisesRegex(CheckError, 'parental rating restriction'):
            validate(self.data, self.manifest)

    def test_empty_music_fixture_cannot_pass(self):
        self.data['relationships'] = {}
        with self.assertRaisesRegex(CheckError, 'music tracks'):
            validate(self.data, self.manifest)

    def test_empty_derived_view_cannot_pass(self):
        self.data['views'][USERS[2]]['next_up'] = []
        with self.assertRaisesRegex(CheckError, 'next up views'):
            validate(self.data, self.manifest)

    def test_count_preserving_playlist_reorder_is_detected(self):
        actual = copy.deepcopy(self.data)
        actual['playlists']['playlist']['items'].reverse()
        self.assertEqual(compare(self.data, actual), ['playlists'])

    def test_same_count_different_membership_is_detected(self):
        actual = copy.deepcopy(self.data)
        actual['collection'][0] = 'different'
        self.assertEqual(compare(self.data, actual), ['collection'])

    def test_missing_subtitle_cannot_silently_skip(self):
        self.data['subtitles']['movie'] = []
        with self.assertRaisesRegex(CheckError, 'English subtitles'):
            validate(self.data, self.manifest)

    def test_local_poster_cannot_stand_in_for_uploaded_artwork(self):
        self.data['custom_artwork']['rgb'] = [255, 165, 0]
        with self.assertRaisesRegex(CheckError, 'uploaded artwork'):
            validate(self.data, self.manifest)

    def test_small_decoder_rounding_is_allowed_but_wrong_color_fails(self):
        expected = {'size': [100, 150], 'rgb': [0, 255, 255]}
        self.assertTrue(same_artwork(expected, {'size': [100, 150], 'rgb': [1, 254, 254]}))
        self.assertFalse(same_artwork(expected, {'size': [100, 150], 'rgb': [255, 165, 0]}))
        self.assertFalse(same_artwork(expected, {'size': [100, 100], 'rgb': [0, 255, 255]}))

    def test_empty_optional_similarity_settings_are_equivalent(self):
        before = {'libraries': {'library': {'TypeOptions': [{
            'Type': 'Movie', 'SimilarItemProviders': [], 'SimilarItemProviderOrder': [],
            'MetadataFetchers': []}]}}}
        after = {'libraries': {'library': {'TypeOptions': [{'Type': 'Movie', 'MetadataFetchers': []}]}}}
        self.assertFalse(compare(before, after))
        after['libraries']['library']['TypeOptions'][0].pop('MetadataFetchers')
        self.assertEqual(compare(before, after), ['libraries'])

    def test_nonempty_provider_order_is_compared_exactly(self):
        before = {'libraries': {'library': {'TypeOptions': [{
            'SimilarItemProviderOrder': ['first', 'second']}]}}}
        after = copy.deepcopy(before)
        after['libraries']['library']['TypeOptions'][0]['SimilarItemProviderOrder'].reverse()
        self.assertEqual(compare(before, after), ['libraries'])

    def test_guid_representation_is_normalized(self):
        self.assertEqual(normalize({'id': 'AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE'}),
                         {'id': 'aaaaaaaabbbbccccddddeeeeeeeeeeee'})


def guid(number):
    return str(uuid.UUID(int=number)).upper()


MOVIE = 'MediaBrowser.Controller.Entities.Movies.Movie'
EPISODE = 'MediaBrowser.Controller.Entities.TV.Episode'
MOVIES = ('allowed_movie', 'rated_movie', 'locked_movie', 'versions_movie', 'private_movie')
AUDIO = 'MediaBrowser.Controller.Entities.Audio.Audio'
BOXSET = 'MediaBrowser.Controller.Entities.Movies.BoxSet'
PLAYLIST = 'MediaBrowser.Controller.Playlists.Playlist'
TRACKS = {0xa1: ('track 1', '/media/music/Artist/Album/1-01 Track.flac'),
          0xa2: ('track 2', '/media/music/Artist/Album/1-02 Track.flac')}
ADULT, CHILD = guid(0xad), guid(0xc1)
# What Jellyfin 12.2 scores the seeded ratings (the oracle's InheritedParentalRating*).
SCORES = {'SAM 13': (13, None), 'FSK 16': (16, None), '-12': (12, None), 'MA15+': (15, 3), '12A': (12, 0)}


def movie_path(key):
    return f'/media/movies/{key}/{key}.mkv'


def canned_10_11_8(path):
    """A stopped 10.11.8 fixture database with only the tables and rows the seeds touch."""
    manifest = {'users': {USERS[1]: uuid.UUID(ADULT).hex, USERS[2]: uuid.UUID(CHILD).hex}}
    with closing(sqlite3.connect(path)) as conn, conn:
        conn.executescript(f'''
            CREATE TABLE BaseItems (Id TEXT PRIMARY KEY, Type TEXT, Name TEXT, Path TEXT, Data TEXT,
                ParentId TEXT REFERENCES BaseItems (Id),
                OwnerId TEXT, TopParentId TEXT, SeriesId TEXT, SeasonId TEXT, PresentationUniqueKey TEXT,
                OfficialRating TEXT, InheritedParentalRatingValue INTEGER, InheritedParentalRatingSubValue INTEGER);
            CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT);
            CREATE TABLE Users (Id TEXT PRIMARY KEY, Username TEXT);
            CREATE TABLE UserData (ItemId TEXT, UserId TEXT, CustomDataKey TEXT, AudioStreamIndex INTEGER,
                IsFavorite INTEGER NOT NULL, LastPlayedDate TEXT, Likes INTEGER, PlayCount INTEGER NOT NULL,
                PlaybackPositionTicks INTEGER NOT NULL, Played INTEGER NOT NULL, Rating REAL,
                SubtitleStreamIndex INTEGER, RetentionDate TEXT, PRIMARY KEY (ItemId, UserId, CustomDataKey));
            CREATE TABLE MediaSegments (Id TEXT NOT NULL PRIMARY KEY, EndTicks INTEGER NOT NULL, ItemId TEXT NOT NULL,
                SegmentProviderId TEXT NOT NULL, StartTicks INTEGER NOT NULL, Type INTEGER NOT NULL);
            INSERT INTO Users VALUES ('{ADULT}', '{USERS[1]}'), ('{CHILD}', '{USERS[2]}');
            INSERT INTO BaseItems (Id, Type, Name, ParentId, TopParentId, SeriesId, SeasonId, OfficialRating)
              VALUES ('{guid(0x5e)}', 'MediaBrowser.Controller.Entities.TV.Season', 'Season 1', NULL, '{guid(0x70)}', NULL, NULL, 'G'),
                     ('{guid(0xe1)}', '{EPISODE}', 'Episode 1', '{guid(0x5e)}', '{guid(0x70)}', '{guid(0x5)}', '{guid(0x5e)}', 'G');
        ''')
        for number, key in enumerate(MOVIES, 1):
            manifest[key] = uuid.UUID(guid(number)).hex
            conn.execute("INSERT INTO BaseItems (Id, Type, Name, Path, OfficialRating, InheritedParentalRatingValue) "
                         "VALUES (?, ?, ?, ?, 'G', 0)", (guid(number), MOVIE, key, movie_path(key)))
        conn.executemany('INSERT INTO BaseItems (Id, Type, Name, Path) VALUES (?, ?, ?, ?)',
                         [(guid(number), AUDIO, name, path) for number, (name, path) in TRACKS.items()])
        # The linked containers as 10.11.8 wrote them: one live member each.
        for number, kind, key, path, member, member_path in (
                (0xb0, BOXSET, 'linked_collection', '%AppDataPath%/collections/Synthetic linked collection [boxset]',
                 guid(MOVIES.index('rated_movie') + 1), movie_path('rated_movie')),
                (0xb1, PLAYLIST, 'linked_playlist', '%AppDataPath%/playlists/Synthetic linked playlist',
                 guid(0xa2), TRACKS[0xa2][1]),
                (0xb2, PLAYLIST, 'linked_pathless', '%AppDataPath%/playlists/Synthetic path-less playlist',
                 guid(0xa1), TRACKS[0xa1][1])):
            manifest[key] = uuid.UUID(guid(number)).hex
            data = {'LinkedChildren': [{'Path': member_path, 'Type': 'Manual', 'ItemId': uuid.UUID(member).hex}]}
            conn.execute('INSERT INTO BaseItems (Id, Type, Name, Path, Data) VALUES (?, ?, ?, ?, ?)',
                         (guid(number), kind, key, path, json.dumps(data)))
        locked = guid(MOVIES.index('locked_movie') + 1)
        conn.executemany('INSERT INTO BaseItemProviders VALUES (?, ?, ?)',
                         [(locked, 'Tmdb', '999999991'), (locked, 'Imdb', 'tt99999991')])
        for key in (str(uuid.UUID(locked)).lower(), '999999991', 'tt99999991'):
            conn.execute("INSERT INTO UserData (ItemId, UserId, CustomDataKey, IsFavorite, LastPlayedDate, PlayCount, "
                         "PlaybackPositionTicks, Played) VALUES (?, ?, ?, 0, '2026-01-06 12:00:00', 0, 2000000000, 0)",
                         (locked, ADULT, key))
    return manifest


def jellyfin_12_2(path, seeds):
    """What Jellyfin 12.2 (and, by contract, Ferrofin) makes of the seeds: scored ratings,
    harmonized rows, the orphaned chain gone with its history on the placeholder, and the
    linked containers' entries migrated into LinkedChildren rows."""
    with closing(sqlite3.connect(path)) as conn, conn:
        for movie, rating in seeds['ratings'].items():
            conn.execute('UPDATE BaseItems SET InheritedParentalRatingValue = ?, InheritedParentalRatingSubValue = ? '
                         "WHERE lower(replace(Id, '-', '')) = ?", (*SCORES[rating], movie))
        winner, loser = seeds['conflict']['keys']
        conn.execute('UPDATE UserData SET (IsFavorite, LastPlayedDate, PlayCount, PlaybackPositionTicks, Played) = '
                     '(SELECT IsFavorite, LastPlayedDate, PlayCount, PlaybackPositionTicks, Played FROM UserData '
                     'WHERE CustomDataKey = ?) WHERE CustomDataKey = ?', (winner, loser))
        orphans = [str(uuid.UUID(item)).upper() for item in seeds['orphans']]
        conn.execute("UPDATE UserData SET ItemId = '00000000-0000-0000-0000-000000000001', "
                     "RetentionDate = '2026-10-12 08:00:00.0000000' WHERE ItemId IN (?, ?)", orphans)
        conn.execute('DELETE FROM BaseItems WHERE Id IN (?, ?)', orphans)
        conn.execute('CREATE TABLE LinkedChildren (ParentId TEXT, ChildId TEXT, ChildType INTEGER, SortOrder INTEGER)')
        for seed in seeds['linked_children'].values():
            conn.executemany('INSERT INTO LinkedChildren VALUES (?, ?, 0, ?)', [
                (str(uuid.UUID(seed['id'])).upper(), str(uuid.UUID(child)).upper(), order)
                for order, child in enumerate(seed['members'])])


class OracleExpectationTest(unittest.TestCase):
    # The synthetic fixture's "Twin Horizon" group: 10.11 serves its alternate under the
    # Video-derived id, every 12.x under the Movie-derived one.
    PRIMARY, AS_VIDEO, AS_MOVIE = ('711d7b0f6790b40fbca3fd771dbb96d3', 'e24bb924be539d0746ec205b0b9536e6',
                                   'ad1cd20859f6c42cfdfd85714b08748d')

    def setUp(self):
        self.baseline = {'versions': [self.PRIMARY, self.AS_VIDEO], 'extras': ['extra']}
        self.oracle = {'versions': [self.PRIMARY, self.AS_MOVIE], 'extras': ['oracle-only']}

    def test_a_10_11_path_expects_the_version_ids_jellyfin_12_2_serves(self):
        expected = expectation('10.11.9', self.baseline, self.oracle, self.oracle)
        self.assertEqual(compare(expected, {'versions': [self.PRIMARY, self.AS_MOVIE], 'extras': ['extra']}), [])
        # Keeping the 10.11 id is not what 12.2 does.
        self.assertEqual(compare(expected, {'versions': [self.PRIMARY, self.AS_VIDEO], 'extras': ['extra']}),
                         ['versions'])

    def test_only_the_oracle_keys_leave_the_source_baseline(self):
        self.assertEqual(FROM_ORACLE, ('versions',))
        expected = expectation('10.11.8', self.baseline, self.oracle, self.oracle)
        self.assertEqual(expected['extras'], ['extra'])
        self.assertEqual(self.baseline['versions'], [self.PRIMARY, self.AS_VIDEO], 'the baseline is not modified')

    def test_a_12_x_path_keeps_its_own_release_baseline(self):
        own = {'versions': ['own-12.1-ids'], 'extras': ['extra']}
        disagreeing = {'versions': [self.PRIMARY, self.AS_VIDEO]}
        # A 12.x source never consults the 10.11 upgrade, even when it disagrees.
        self.assertIs(expectation('12.1', own, self.oracle, disagreeing), own)

    def test_the_oracle_must_agree_with_the_real_10_11_upgrade(self):
        upgraded = {'versions': [self.PRIMARY, self.AS_VIDEO]}
        with self.assertRaisesRegex(CheckError, 'serve different versions'):
            expectation('10.11.8', self.baseline, self.oracle, upgraded)


class MergedVersionsExpectationTest(unittest.TestCase):
    """gl-1954: Jellyfin 12.0's scan lists each pair merged by hand apart; 12.1 on that database
    and 12.4 list one, and so does Ferrofin. Only the merged movies' entries move."""
    # One merged pair: 12.0 lists both, 12.4 hides the version.
    PRIMARY, VERSION, OTHER = 'aa' * 16, 'bb' * 16, 'cc' * 16
    MERGED = [PRIMARY, VERSION]

    def snapshot(self, listed):
        return {'visibility': {USERS[1]: sorted([*listed, self.OTHER]), USERS[2]: sorted([*listed])},
                'relationships': {**{item: {'Name': item} for item in listed}, self.OTHER: {'Name': 'other'}},
                'subtitles': {**{item: [['eng', True, 'subrip']] for item in listed}, self.OTHER: []},
                'versions': ['own']}

    def setUp(self):
        self.baseline = self.snapshot([self.PRIMARY, self.VERSION])   # what 12.0 served
        self.oracle = self.snapshot([self.PRIMARY])                    # what 12.4 serves
        self.oracle['versions'] = ['oracle']

    def test_a_12_0_source_takes_the_merged_movies_entries_from_the_oracle(self):
        self.assertEqual(MERGED_KEYS, ('visibility', 'relationships', 'subtitles'))
        expected = expectation('12.0', self.baseline, self.oracle, {}, merged=self.MERGED, through_12_0=self.oracle)
        self.assertEqual(compare(expected, self.snapshot([self.PRIMARY])), [])
        # Listing the version apart, as 12.0 did, is not what 12.1 and later do on that database.
        self.assertEqual(sorted(compare(expected, self.snapshot([self.PRIMARY, self.VERSION]))),
                         ['relationships', 'subtitles', 'visibility'])
        self.assertEqual(self.baseline['visibility'][USERS[1]], sorted([self.PRIMARY, self.VERSION, self.OTHER]),
                         'the baseline is not modified')

    def test_every_other_entry_stays_the_12_0_baseline(self):
        expected = expectation('12.0', self.baseline, self.oracle, {}, merged=self.MERGED, through_12_0=self.oracle)
        self.assertEqual(expected['versions'], ['own'], 'whole keys never come from the oracle')
        self.assertEqual(expected['relationships'][self.OTHER], {'Name': 'other'})
        self.assertIn(self.OTHER, expected['visibility'][USERS[1]])
        # Another movie that only the 12.0 baseline lists is still expected.
        self.baseline['visibility'][USERS[1]].append('dd' * 16)
        expected = expectation('12.0', self.baseline, self.oracle, {}, merged=self.MERGED, through_12_0=self.oracle)
        self.assertIn('dd' * 16, expected['visibility'][USERS[1]])

    def test_the_oracle_must_agree_with_the_real_upgrade_of_the_12_0_database(self):
        with self.assertRaisesRegex(CheckError, 'merged movies'):
            expectation('12.0', self.baseline, self.oracle, {}, merged=self.MERGED, through_12_0=self.baseline)

    def test_a_12_0_source_without_the_merged_ids_or_the_upgrade_is_refused(self):
        for merged, through in (((), self.oracle), (self.MERGED, None)):
            with self.assertRaisesRegex(CheckError, 'rebuild the fixtures'):
                expectation('12.0', self.baseline, self.oracle, {}, merged=merged, through_12_0=through)

    def test_other_12_x_sources_keep_their_own_baseline(self):
        for version in ('12.1', '12.2', '12.4'):
            self.assertIs(expectation(version, self.baseline, self.oracle, {}, merged=self.MERGED,
                                      through_12_0=self.baseline), self.baseline)


class BeforeFirstScanTest(unittest.TestCase):
    """gl-1953: before its first scan a pre-12.2 source serves the rated series' unrated season and
    episodes to the child, as MigrateRatingLevels leaves them."""
    SEASON, EPISODES = str(uuid.UUID('11' * 16)).upper(), [str(uuid.UUID(h * 16)).upper() for h in ('22', '33')]
    MANIFEST = {'rated_series': {'season': SEASON, 'episodes': EPISODES}}

    def expected(self):
        return normalize({'visibility': {USERS[1]: ['44' * 16], USERS[2]: ['55' * 16]},
                          'views': {USERS[1]: {'folders': {'66' * 16: {'Played': True, 'UnplayedItemCount': 0}}},
                                    USERS[2]: {'resume': [], 'folders': {}}}})

    def test_the_child_sees_the_unrated_episodes_and_the_unplayed_season(self):
        expected = self.expected()
        held = before_first_scan(expected, self.MANIFEST)
        episodes = [uuid.UUID(e).hex for e in self.EPISODES]
        self.assertEqual(held['visibility'][USERS[2]], sorted(['55' * 16, *episodes]))
        self.assertEqual(held['views'][USERS[2]]['folders'], {'11' * 16: {'Played': False, 'UnplayedItemCount': 2}})
        self.assertEqual(held['views'][USERS[2]]['resume'], [])
        self.assertEqual(held['visibility'][USERS[1]], ['44' * 16], 'the adult is unchanged')
        self.assertEqual(held['views'][USERS[1]], expected['views'][USERS[1]])
        self.assertEqual(expected['visibility'][USERS[2]], ['55' * 16], 'the expectation is not modified')

    def test_the_post_scan_expectation_still_fails_the_pre_scan_answer(self):
        # The allowance belongs to the stages before the scan only: the scan's answer must hide them.
        expected = self.expected()
        pre_scan = before_first_scan(expected, self.MANIFEST)
        self.assertEqual(sorted(compare(expected, pre_scan)), ['views', 'visibility'])

    def test_a_fixture_without_the_rated_series_ids_is_refused(self):
        with self.assertRaisesRegex(CheckError, 'rebuild it'):
            before_first_scan(self.expected(), {})

    def test_only_the_pre_scan_stages_of_a_pre_12_2_source_take_the_allowance(self):
        expected = self.expected()
        allowed = before_first_scan(expected, self.MANIFEST)
        for version in ('10.11.8', '10.11.11', '12.0', '12.1'):
            for stage in ('adoption', 'restart'):
                self.assertEqual(held_to(stage, version, expected, self.MANIFEST), allowed, (version, stage))
            for stage in ('scan', 'second scan'):
                self.assertIs(held_to(stage, version, expected, self.MANIFEST), expected, (version, stage))
        # A source that already ran 12.2's routines was scored by its own scan: every stage is exact.
        for version in RUNS_12_2_ROUTINES:
            for stage in ('adoption', 'restart', 'scan', 'second scan'):
                self.assertIs(held_to(stage, version, expected, self.MANIFEST), expected, (version, stage))


class ServerReadyTest(unittest.TestCase):
    def test_ready_waits_out_the_10_11_setup_server(self):
        # 10.11's SetupServer answers /System/Info/Public during migrations and 503s the
        # rest (SetupServer.cs); a seed call sent then is reset at the hand-over (gl-662).
        # The main host then answers /System/Ping before startup completes.
        phase = ['setup']
        answers = {'setup': '/System/Info/Public', 'starting': '/System/Ping'}

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                self.send_response(200 if phase[0] == 'main' or self.path == answers[phase[0]] else 503)
                self.send_header('Content-Type', 'application/json')
                self.end_headers()
                self.wfile.write(b'{}')
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        ready = threading.Thread(target=synthetic_fixture.Api(f'http://127.0.0.1:{server.server_port}').ready,
                                 kwargs={'timeout': 30}, daemon=True)
        ready.start()
        for current in answers:
            phase[0] = current
            ready.join(1.5)
            self.assertTrue(ready.is_alive(), f'ready() returned in the {current} phase')
        phase[0] = 'main'
        ready.join(10)
        self.assertFalse(ready.is_alive())

    def test_ready_waits_out_an_answer_that_is_cut_off(self):
        # The setup server closes its port while it sends the 503 page: http.client.IncompleteRead, no OSError.
        cut = []

        class Handler(BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, *_args):
                pass

            def do_GET(self):
                self.send_response(200 if cut else 503)
                self.send_header('Content-Type', 'application/json')
                if cut:
                    self.send_header('Content-Length', '2')
                    self.end_headers()
                    self.wfile.write(b'{}')
                    return
                cut.append(self.path)
                self.send_header('Transfer-Encoding', 'chunked')
                self.end_headers()
                self.wfile.write(b'40\r\nhalf a page')
                self.close_connection = True
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        synthetic_fixture.Api(f'http://127.0.0.1:{server.server_port}').ready(timeout=10)
        self.assertEqual(cut, ['/System/Ping'])

    def test_a_refused_request_names_its_query_and_the_body(self):
        # Jellyfin answers an exception with a bare 400 body; the error must still tell
        # which request it was (gl-952: GET /Items?parentId=<a removed collection>).
        body = b'Error processing request.' + b'x' * 500

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                self.send_response(400)
                self.end_headers()
                self.wfile.write(body)
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        api = synthetic_fixture.Api(f'http://127.0.0.1:{server.server_port}')
        with self.assertRaises(CheckError) as raised:
            api.get(f'/Items/{uuid.uuid4()}', userId='u', parentId='p')
        expected = body[:synthetic_fixture.REASON_BYTES]
        self.assertEqual(str(raised.exception),
                         f"synthetic fixture GET /Items/<id> returned 400 (query ['parentId', 'userId'], body {expected!r})")


class SeededAdoptionTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.source = self.dir / 'source.db'
        self.manifest = canned_10_11_8(self.source)
        self.seeds = seed_database(self.source, self.manifest)
        self.manifest['seeds'] = self.seeds
        self.oracle_db, self.adopted = self.dir / 'oracle.db', self.dir / 'adopted.db'
        for target in (self.oracle_db, self.adopted):
            shutil.copyfile(self.source, target)
            jellyfin_12_2(target, self.seeds)
        # The child's limit is PG-13 (13).
        child = sorted(movie for movie, rating in self.seeds['ratings'].items() if SCORES[rating][0] <= 13)
        # The child resumes the allowed movie; harmonized, the adult's conflict is played.
        allowed = self.manifest['allowed_movie']
        linked = self.seeds['linked_children']
        self.oracle = {'visibility': {USERS[1]: sorted(self.seeds['ratings']), USERS[2]: child},
                       'views': {USERS[1]: {'resume': ['episode']}, USERS[2]: {'resume': [allowed]}},
                       'linked_children': {'collection': sorted(linked['collection']['members']),
                                           'playlist': linked['playlist']['members'],
                                           'pathless': linked['pathless']['members']}}
        self.actual = copy.deepcopy(self.oracle)
        # What the 10.11.8 fixture itself still holds: the chain, with its history.
        self.state = seed_state(self.source, self.seeds)

    def sql(self, path, statement, *args):
        with closing(sqlite3.connect(path)) as conn, conn:
            conn.execute(statement, args)

    def failures(self):
        with closing(sqlite3.connect(self.adopted)) as conn, closing(sqlite3.connect(self.oracle_db)) as oracle:
            return seed_failures(conn, self.actual, self.seeds, self.state, oracle, self.oracle)

    def test_seeds_land_in_the_10_11_8_database(self):
        with closing(sqlite3.connect(self.source)) as conn:
            ratings = dict(conn.execute('SELECT Name, OfficialRating FROM BaseItems WHERE Type = ?', (MOVIE,)))
            rows = conn.execute("SELECT CustomDataKey, LastPlayedDate, PlayCount, PlaybackPositionTicks, Played "
                                "FROM UserData WHERE UserId = ? AND ItemId = ? ORDER BY 1",
                                (ADULT, guid(3))).fetchall()
            orphans = orphaned_items(conn)
            chain = conn.execute('SELECT Id, ParentId, Type, SeriesId, TopParentId FROM BaseItems '
                                 "WHERE Name LIKE 'Synthetic orphan%' ORDER BY Name").fetchall()
            history = conn.execute('SELECT ItemId, CustomDataKey, Played, PlayCount FROM UserData '
                                   'WHERE ItemId = ?', (chain[1][0],)).fetchall()
        self.assertEqual(ratings, {'allowed_movie': 'SAM 13', 'rated_movie': 'FSK 16', 'locked_movie': '-12',
                                   'versions_movie': 'MA15+', 'private_movie': '12A'})
        # Exactly upstream's two conflicting rows; the GUID-keyed row that agreed with
        # neither (and would have won on date) is gone.
        self.assertEqual(rows, [('999999991', '2023-08-14 00:00:00', 9, 0, 1),
                                ('tt99999991', '2021-12-31 00:00:00', 7, 490, 0)])
        self.assertEqual(orphans, set(self.seeds['orphans']))
        self.assertEqual([row[2:] for row in chain], [(EPISODE, None, None)] * 2)
        self.assertEqual(chain[1][1], chain[0][0])
        self.assertTrue(chain[0][0].isupper() and '-' in chain[0][0], 'ids are spelled like the source rows')
        self.assertEqual(history, [(chain[1][0], self.seeds['orphan_history']['key'], 1, 3)])

    def test_media_segments_land_on_the_locked_movie_under_the_plugins_provider_id(self):
        with closing(sqlite3.connect(self.source)) as conn:
            rows = conn.execute('SELECT ItemId, SegmentProviderId, Type, StartTicks, EndTicks FROM MediaSegments '
                                'ORDER BY Type').fetchall()
        # GetProviderId("Intro Skipper"): MD5 of "intro skipper" in UTF-16LE, as a .NET Guid.
        provider = 'b0338b450421c081992860f1d02f261f'
        self.assertEqual(rows, [(guid(3), provider, 4, 5_700_000_000, 6_000_000_000),
                                (guid(3), provider, 5, 0, 300_000_000)])

    def test_a_fixture_with_an_empty_digest_table_fails_its_build(self):
        from table_digests import TABLES
        db = str(Path(self.source).with_name('populated.db'))
        with closing(sqlite3.connect(db)) as conn, conn:
            for table in TABLES:
                conn.execute(f'CREATE TABLE "{table}" (Id INTEGER)')
                conn.execute(f'INSERT INTO "{table}" VALUES (1)')
        synthetic_fixture.require_populated(db)
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.execute('DELETE FROM "KeyframeData"')
        with self.assertRaisesRegex(CheckError, r"no rows in KeyframeData$"):
            synthetic_fixture.require_populated(db)
        # A fixture without seed_database may lack only what it writes.
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.execute('INSERT INTO "KeyframeData" VALUES (1)')
            conn.execute('DELETE FROM "MediaSegments"')
        synthetic_fixture.require_populated(db, synthetic_fixture.SEEDED_ONLY)
        with self.assertRaisesRegex(CheckError, r"no rows in MediaSegments$"):
            synthetic_fixture.require_populated(db)
        # A table the schema lacks fails the same way.
        with self.assertRaisesRegex(CheckError, "no rows in MediaStreamInfos"):
            synthetic_fixture.require_populated(self.source)

    def test_linked_children_seeds_land_beside_the_live_member(self):
        linked = self.seeds['linked_children']
        rated, allowed, locked, versions = (uuid.UUID(guid(MOVIES.index(key) + 1)).hex for key in (
            'rated_movie', 'allowed_movie', 'locked_movie', 'versions_movie'))
        first, second = (uuid.UUID(guid(number)).hex for number in TRACKS)
        with closing(sqlite3.connect(self.source)) as conn:
            stored = {role: json.loads(conn.execute('SELECT Data FROM BaseItems WHERE Id = ?', (
                str(uuid.UUID(seed['id'])).upper(),)).fetchone()[0])['LinkedChildren'] for role, seed in linked.items()}
            items = {row[0] for row in conn.execute("SELECT lower(replace(Id, '-', '')) FROM BaseItems")}
        self.assertEqual(stored, {role: seed['entries'] for role, seed in linked.items()})
        collection, playlist, pathless = (linked[role]['entries'] for role in ('collection', 'playlist', 'pathless'))
        self.assertEqual(collection[0], {'Path': movie_path('rated_movie'), 'Type': 'Manual', 'ItemId': rated})
        # Only the live members' cached ItemIds have rows; the unindexed path is the member's subtitle.
        cached = [entry['ItemId'] for entry in collection + playlist + pathless if 'ItemId' in entry]
        self.assertEqual([item in items for item in cached], [True, False, False, False, True, False, True, True])
        self.assertEqual(collection[3]['Path'], '/media/movies/rated_movie/rated_movie.eng.srt')
        self.assertEqual(collection[4], {'Path': collection[3]['Path'], 'Type': 'Manual', 'LibraryItemId': locked})
        # The path outranks LibraryItemId, so the versions movie never becomes a member.
        self.assertEqual(collection[5], {'Path': movie_path('allowed_movie'), 'Type': 'Manual', 'LibraryItemId': versions})
        # From the container's folder one relative entry reaches the other track and one no
        # item; from "/" (where 10.11's clean-up looks) both reach it.
        folder = '/config/data/playlists/Synthetic linked playlist'
        for entry, from_folder in ((playlist[2], TRACKS[0xa1][1]), (playlist[3], '/config/media/music/Artist/Album/'
                                                                   '1-01 Track.flac')):
            self.assertFalse(posixpath.isabs(entry['Path']))
            self.assertEqual(posixpath.normpath(posixpath.join(folder, entry['Path'])), from_folder)
            self.assertEqual(posixpath.normpath(posixpath.join('/', entry['Path'])), TRACKS[0xa1][1])
        self.assertEqual(playlist[2]['LibraryItemId'], second, 'the relative path outranks LibraryItemId')
        self.assertEqual(playlist[4], {'Path': TRACKS[0xa1][1], 'Type': 'Manual', 'ItemId': second})
        self.assertEqual([sorted(entry) for entry in pathless[1:]], [['LibraryItemId', 'Type']] * 2)
        self.assertEqual([entry['LibraryItemId'] in items for entry in pathless[1:]], [True, False])
        self.assertEqual(linked['collection']['members'], [rated, allowed, locked])
        self.assertEqual(linked['playlist']['members'], [second, second, first, second])
        self.assertEqual(linked['pathless']['members'], [first, second])

    def test_a_linked_container_without_its_live_member_cannot_be_seeded(self):
        # A collection's first refresh can reload an empty collection.xml.
        source = self.dir / 'empty.db'
        manifest = canned_10_11_8(source)
        self.sql(source, "UPDATE BaseItems SET Data = '{\"LinkedChildren\":[]}' WHERE Name = 'linked_collection'")
        with self.assertRaisesRegex(CheckError, 'the linked collection has no live member'):
            seed_database(source, manifest)

    def test_the_seed_waits_until_10_11_8_has_saved_each_live_member(self):
        # 10.11.8 first saves a new playlist's member with its Path only; the ItemId comes
        # with the queued refresh, which no API reports (gl-603).
        source = self.dir / 'pending.db'
        manifest = canned_10_11_8(source)
        member = uuid.UUID(guid(0xa2)).hex
        self.sql(source, "UPDATE BaseItems SET Data = json_remove(Data, '$.LinkedChildren[0].ItemId') "
                         "WHERE Name = 'linked_playlist'")
        with self.assertRaisesRegex(CheckError, 'the linked playlist has no live member after 0 s'):
            wait_for_live_members(source, manifest, timeout=0)
        refresh = threading.Timer(0.2, self.sql, (source, "UPDATE BaseItems SET Data = json_set(Data, "
                                  "'$.LinkedChildren[0].ItemId', ?) WHERE Name = 'linked_playlist'", member))
        refresh.start()
        self.addCleanup(refresh.cancel)
        wait_for_live_members(source, manifest, timeout=30, interval=0.1)

    def test_a_linked_container_is_checked_only_where_the_source_held_its_seeds(self):
        pathless = self.seeds['linked_children']['pathless']
        # 10.11.9+'s startup clean-up dropped the path-less entries before Ferrofin saw them,
        # and its save of the container left the live entry without its cached id.
        dropped = copy.deepcopy(self.state)
        dropped['linked_children']['pathless'] = [{'Path': pathless['entries'][0]['Path'], 'Type': 'Manual'}]
        validate_seed_state(dropped, self.seeds, '10.11.9')
        with self.assertRaisesRegex(CheckError, 'did not keep the seeded pathless LinkedChildren'):
            validate_seed_state(self.state, self.seeds, '10.11.9')
        # Elsewhere a re-cached id still fails: only the container the clean-up saves is spared.
        recached = copy.deepcopy(dropped)
        del recached['linked_children']['playlist'][1]['ItemId']
        with self.assertRaisesRegex(CheckError, 'did not keep the seeded playlist LinkedChildren'):
            validate_seed_state(recached, self.seeds, '10.11.9')
        with self.assertRaisesRegex(CheckError, 'did not keep the seeded pathless LinkedChildren'):
            validate_seed_state(dropped, self.seeds, '10.11.8')
        self.sql(self.adopted, 'DELETE FROM LinkedChildren WHERE ParentId = ? AND SortOrder = 1',
                 str(uuid.UUID(pathless['id'])).upper())
        self.actual['linked_children']['pathless'] = pathless['members'][:1]
        self.assertEqual(self.failures(), ['seeded pathless LinkedChildren differ from Jellyfin 12.4',
                                           'seeded pathless LinkedChildren are served differently from Jellyfin 12.4'])
        self.state = dropped
        self.assertEqual(self.failures(), [])
        # A 12.x source holds the migrated members, so the container is checked there too.
        self.state = seed_state(self.oracle_db, self.seeds)
        self.assertEqual(self.failures(), ['seeded pathless LinkedChildren differ from Jellyfin 12.4',
                                           'seeded pathless LinkedChildren are served differently from Jellyfin 12.4'])

    def test_a_linked_child_resolved_unlike_jellyfin_12_2_fails(self):
        collection, playlist = (str(uuid.UUID(self.seeds['linked_children'][role]['id'])).upper()
                                for role in ('collection', 'playlist'))
        locked = guid(MOVIES.index('locked_movie') + 1)
        # The LibraryItemId fallback ignored, and the playlist's repeat collapsed.
        for statement, args, failure in (
                ('DELETE FROM LinkedChildren WHERE ParentId = ? AND ChildId = ?', (collection, locked), 'collection'),
                ('DELETE FROM LinkedChildren WHERE ParentId = ? AND SortOrder = ?', (playlist, 1), 'playlist')):
            with self.subTest(failure=failure):
                self.adopted.unlink()
                shutil.copyfile(self.oracle_db, self.adopted)
                self.sql(self.adopted, statement, *args)
                self.assertEqual(self.failures(), [f'seeded {failure} LinkedChildren differ from Jellyfin 12.4'])
        shutil.copyfile(self.oracle_db, self.adopted)
        # Order is membership for a playlist.
        self.sql(self.adopted, 'UPDATE LinkedChildren SET SortOrder = 3 - SortOrder WHERE ParentId = ?', playlist)
        self.assertEqual(self.failures(), ['seeded playlist LinkedChildren differ from Jellyfin 12.4'])
        shutil.copyfile(self.oracle_db, self.adopted)
        self.actual['linked_children']['playlist'] = self.actual['linked_children']['playlist'][1:]
        self.assertEqual(self.failures(), ['seeded playlist LinkedChildren are served differently from Jellyfin 12.4'])

    def test_seeding_twice_changes_nothing(self):
        with closing(sqlite3.connect(self.source)) as conn:
            dump = list(conn.iterdump())
        self.assertEqual(seed_database(self.source, self.manifest), self.seeds)
        with closing(sqlite3.connect(self.source)) as conn:
            self.assertEqual(list(conn.iterdump()), dump)

    def test_an_adoption_that_matches_jellyfin_12_2_passes(self):
        self.assertEqual(self.failures(), [])

    def test_the_12_0_lineage_drops_the_chain_and_keeps_the_other_seeds(self):
        # Jellyfin 12.0 cannot migrate a database holding the chain, so its copy drops it.
        with closing(sqlite3.connect(self.source)) as conn:
            before = conn.execute('SELECT COUNT(*) FROM BaseItems').fetchone()[0]
        drop_dangling_chain(self.source, self.seeds)
        with closing(sqlite3.connect(self.source)) as conn:
            self.assertEqual(orphaned_items(conn), set())
            self.assertEqual(conn.execute('SELECT COUNT(*) FROM BaseItems').fetchone()[0], before - 2)
        state = seed_state(self.source, self.seeds)
        self.assertEqual((state['orphans'], state['history']), ([], None))
        self.assertEqual(state['ratings'], self.seeds['ratings'])
        self.assertEqual(sorted(state['conflict']), sorted(self.seeds['conflict']['keys']))
        drop_dangling_chain(self.source, self.seeds)  # idempotent
        self.assertEqual(seed_state(self.source, self.seeds), state)

    def test_a_12_0_lineage_adoption_is_checked_only_for_survivors(self):
        with_chain = self.dir / 'with-chain.db'
        shutil.copyfile(self.source, with_chain)
        drop_dangling_chain(self.source, self.seeds)
        self.state = seed_state(self.source, self.seeds)
        # Adopted from the chain-free source: no placeholder history exists, and none is demanded.
        shutil.copyfile(self.source, self.adopted)
        jellyfin_12_2(self.adopted, self.seeds)
        self.assertEqual(self.failures(), [])
        # A chain item that survives is still caught.
        orphan = str(uuid.UUID(self.seeds['orphans'][0])).upper()
        with closing(sqlite3.connect(self.adopted)) as conn, conn:
            conn.execute('ATTACH ? AS chain', (str(with_chain),))
            conn.execute('INSERT INTO BaseItems SELECT * FROM chain.BaseItems WHERE Id = ?', (orphan,))
        self.assertEqual(self.failures(), ['seeded orphaned items survive'])

    def test_a_score_from_older_tables_fails(self):
        # Jellyfin 12.1 scored "-12" as -12; "SAM 13" was unrated before 12.2.
        for rating, value in (('-12', -12), ('SAM 13', None)):
            with self.subTest(rating=rating):
                self.sql(self.adopted, 'UPDATE BaseItems SET InheritedParentalRatingValue = ? WHERE OfficialRating = ?',
                         value, rating)
                self.assertEqual(self.failures(), ['seeded ratings differ from Jellyfin 12.4'])
                self.sql(self.adopted, 'UPDATE BaseItems SET InheritedParentalRatingValue = ? WHERE OfficialRating = ?',
                         SCORES[rating][0], rating)

    def test_a_visibility_change_fails(self):
        self.actual['visibility'][USERS[2]].append(
            next(movie for movie, rating in self.seeds['ratings'].items() if rating == 'FSK 16'))
        self.assertEqual(self.failures(), ['seeded rating visibility differs from Jellyfin 12.4'])

    def test_unharmonized_or_differently_harmonized_user_data_fails(self):
        self.sql(self.adopted, "UPDATE UserData SET Played = 0, PlaybackPositionTicks = 490 WHERE CustomDataKey = 'tt99999991'")
        self.assertEqual(self.failures(), ['seeded conflicting user data differs from Jellyfin 12.4'])

    def test_the_same_instant_written_differently_passes(self):
        self.sql(self.adopted, "UPDATE UserData SET LastPlayedDate = '2023-08-14 00:00:00.0000000' "
                 "WHERE CustomDataKey = 'tt99999991'")
        self.assertEqual(self.failures(), [])

    def test_a_surviving_orphan_fails(self):
        self.sql(self.adopted, "INSERT INTO BaseItems (Id, Type) VALUES (?, 'x')",
                 str(uuid.UUID(self.seeds['orphans'][1])).upper())
        self.assertEqual(self.failures(), ['seeded orphaned items survive'])

    def test_orphaned_history_must_stay_on_the_placeholder_with_a_retention_date(self):
        key = self.seeds['orphan_history']['key']
        for statement in ('UPDATE UserData SET RetentionDate = NULL WHERE CustomDataKey = ?',
                          'DELETE FROM UserData WHERE CustomDataKey = ?'):
            with self.subTest(statement=statement):
                self.adopted.unlink()
                shutil.copyfile(self.oracle_db, self.adopted)
                self.sql(self.adopted, statement, key)
                self.assertEqual(self.failures(), ['seeded orphaned history is not on the placeholder item'])

    def test_the_oracle_must_have_scored_every_seeded_rating(self):
        validate_oracle(self.oracle_db, self.manifest)
        with self.assertRaisesRegex(CheckError, 'lacks the database seeds'):
            validate_oracle(self.oracle_db, {})
        # NULL is unscored; so is 0, the stale 10.11.8 value of a movie that was G.
        for value in (None, 0):
            with self.subTest(value=value):
                self.sql(self.oracle_db, "UPDATE BaseItems SET InheritedParentalRatingValue = ? "
                         "WHERE OfficialRating = 'SAM 13'", value)
                with self.assertRaisesRegex(CheckError, 'Jellyfin 12.4 left a seeded rating unscored'):
                    validate_oracle(self.oracle_db, self.manifest)
                with self.assertRaisesRegex(CheckError, 'Jellyfin 12.3 left a seeded rating unscored'):
                    validate_oracle(self.oracle_db, self.manifest, '12.3')

    def test_the_seed_state_records_what_each_release_left(self):
        self.assertEqual(self.state['ratings'], self.seeds['ratings'])
        self.assertEqual(sorted(self.state['conflict']), sorted(self.seeds['conflict']['keys']))
        self.assertEqual(self.state['orphans'], sorted(self.seeds['orphans']))
        self.assertEqual(self.state['history'], 'item')
        linked = self.seeds['linked_children']
        self.assertEqual(self.state['linked_children'], {role: seed['entries'] for role, seed in linked.items()})
        validate_seed_state(self.state, self.seeds, '10.11.8')
        oracle = seed_state(self.oracle_db, self.seeds)
        self.assertEqual((oracle['orphans'], oracle['history']), ([], 'placeholder'))
        self.assertEqual(oracle['linked_children'], {role: seed['members'] for role, seed in linked.items()})
        # 12.2 and the releases after it that add no migration keep 12.2's routines' result.
        self.assertEqual(RUNS_12_2_ROUTINES, ('12.2', '12.3', '12.4'))
        for version in RUNS_12_2_ROUTINES:
            validate_seed_state(oracle, self.seeds, version)
        # The state survives its JSON file unchanged.
        self.assertEqual(json.loads(json.dumps(oracle)), oracle)

    def test_a_release_that_lost_a_seed_fails_its_build(self):
        harmonized = seed_state(self.oracle_db, self.seeds)
        cases = [
            ('10.11.9', {**self.state, 'ratings': {**self.state['ratings'], self.manifest['allowed_movie']: 'G'}},
             'did not keep the seeded ratings'),
            ('10.11.9', {**self.state, 'conflict': dict(list(self.state['conflict'].items())[:1])},
             'did not keep the seeded conflicting user data'),
            ('12.1', harmonized, 'changed the seeded conflicting user data'),
            ('12.2', self.state, 'Jellyfin 12.2 did not harmonize'),
            ('12.4', self.state, 'Jellyfin 12.4 did not harmonize'),
        ]
        # A 10.11 save that re-caches a stale id from its path, and a 12.x that dropped a member.
        recached = copy.deepcopy(self.state)
        recached['linked_children']['collection'][1]['ItemId'] = recached['linked_children']['collection'][0]['ItemId']
        unresolved = copy.deepcopy(harmonized)
        unresolved['linked_children']['playlist'].pop()
        cases += [('10.11.10', recached, 'did not keep the seeded collection LinkedChildren'),
                  ('12.2', unresolved, 'did not resolve the seeded playlist LinkedChildren')]
        for version, state, message in cases:
            with self.subTest(message=message), self.assertRaisesRegex(CheckError, message):
                validate_seed_state(state, self.seeds, version)

    def test_the_chain_check_applies_only_where_the_source_still_had_the_history(self):
        # An older release's clean-up may have dropped the second orphan's history before
        # Ferrofin ever saw it; that is not Ferrofin's loss.
        self.sql(self.adopted, 'DELETE FROM UserData WHERE CustomDataKey = ?', self.seeds['orphan_history']['key'])
        self.assertEqual(self.failures(), ['seeded orphaned history is not on the placeholder item'])
        self.state['history'] = None
        self.assertEqual(self.failures(), [])
        # Already detached in the source (Jellyfin's own clean-up): still required.
        self.state['history'] = 'placeholder'
        self.assertEqual(self.failures(), ['seeded orphaned history is not on the placeholder item'])

    def test_a_seeded_movies_resume_membership_follows_the_oracle(self):
        self.actual['views'][USERS[2]]['resume'] = []
        self.assertEqual(self.failures(), ['seeded movie resume differs from Jellyfin 12.4'])
        self.actual = copy.deepcopy(self.oracle)
        # The unharmonized loser (position 490, unplayed) would make the conflict resumable.
        self.actual['views'][USERS[1]]['resume'].append(self.seeds['conflict']['item'])
        self.assertEqual(self.failures(), ['seeded movie resume differs from Jellyfin 12.4'])

    def test_the_chain_is_written_even_where_foreign_keys_are_enforced(self):
        source = self.dir / 'enforced.db'
        manifest = canned_10_11_8(source)
        real = sqlite3.connect

        def enforcing(*args, **kwargs):
            conn = real(*args, **kwargs)
            conn.execute('PRAGMA foreign_keys = ON')
            return conn

        with patch.object(synthetic_fixture.sqlite3, 'connect', enforcing):
            seeds = seed_database(source, manifest)
        with closing(sqlite3.connect(source)) as conn:
            self.assertEqual(orphaned_items(conn), set(seeds['orphans']))
            self.assertEqual(len(conn.execute('PRAGMA foreign_key_check').fetchall()), 1)

    def test_per_release_comparison_leaves_seeded_items_to_the_oracle(self):
        movie, orphan = self.seeds['conflict']['item'], self.seeds['orphans'][1]
        allowed = self.manifest['allowed_movie']
        expected = {'visibility': {USERS[2]: [movie, 'other']},
                    'views': {USERS[1]: {'resume': [movie, 'episode']}, USERS[2]: {'resume': [allowed]}},
                    'relationships': {orphan: {'Type': 'Episode'}, movie: {'Type': 'Movie'}}}
        actual = {'visibility': {USERS[2]: ['other']},
                  'views': {USERS[1]: {'resume': ['episode']}, USERS[2]: {'resume': [allowed]}},
                  'relationships': {movie: {'Type': 'Movie'}}}
        # The linked containers follow Jellyfin 12.2, never the source release.
        expected['linked_children'] = {'playlist': ['as 10.11 serves them']}
        actual['linked_children'] = {'playlist': ['as 12.2 resolves them']}
        orphans = set(self.seeds['orphans'])
        self.assertEqual(compare(comparable(expected, self.seeds, orphans), comparable(actual, self.seeds, orphans)), [])
        self.assertIn('linked_children', expected, 'the snapshot itself is not modified')
        # The seeded movie itself must survive; only its visibility follows Jellyfin 12.2.
        del actual['relationships'][movie]
        self.assertEqual(compare(comparable(expected, self.seeds, orphans), comparable(actual, self.seeds, orphans)),
                         ['relationships'])
        actual['relationships'][movie] = {'Type': 'Movie'}
        actual['visibility'][USERS[2]] = []
        self.assertEqual(compare(comparable(expected, self.seeds, orphans), comparable(actual, self.seeds, orphans)),
                         ['visibility'])
        # Only the conflicting movie leaves the views: the child's resume of the allowed
        # (seeded-rating) movie is still compared release by release.
        actual['visibility'][USERS[2]] = ['other']
        actual['views'][USERS[2]]['resume'] = []
        self.assertEqual(compare(comparable(expected, self.seeds, orphans), comparable(actual, self.seeds, orphans)),
                         ['views'])

    def test_the_matrix_refuses_to_run_without_the_12_4_oracle(self):
        # Checked before any container starts or any fixture is copied.
        with self.assertRaisesRegex(CheckError, 'Jellyfin 12.4 oracle missing; build jellyfin-12.4-from-123 first'):
            run_matrix(self.dir, 'unused-image', None, 0)
        self.assertFalse((self.dir / 'work').exists())

    def test_the_matrix_refuses_to_run_without_the_real_10_11_upgrade(self):
        from synthetic import recipe
        oracle = self.dir / ORACLE
        oracle.mkdir()
        (oracle / 'synthetic-ready.json').write_text(json.dumps({'recipe': recipe()}))
        (oracle / 'preservation.json').write_text('{}')
        with self.assertRaisesRegex(CheckError, 'build jellyfin-12.4-from-10 first'):
            run_matrix(self.dir, 'unused-image', None, 0)
        self.assertFalse((self.dir / 'work').exists())

    def test_the_matrix_refuses_a_12_0_source_without_the_real_12_0_upgrade(self):
        from synthetic import recipe
        for name in (ORACLE, UPGRADED_FROM_10):
            ready = self.dir / name
            ready.mkdir()
            (ready / 'synthetic-ready.json').write_text(json.dumps({'recipe': recipe()}))
            (ready / 'preservation.json').write_text('{}')
        # Checked before any container starts, for a full run and for the 12.0 source alone.
        for only in (None, 'jellyfin-12.0'):
            with self.assertRaisesRegex(CheckError, f'build {UPGRADED_FROM_12_0} first'):
                run_matrix(self.dir, 'unused-image', only, 0)
            self.assertFalse((self.dir / 'work' / 'jellyfin-10.11.8').exists())

    def test_a_refused_matrix_leaves_the_last_report_alone(self):
        # a refusal (no oracle; a recipe change; a previous run's copy still in work/) happens before any fixture starts,
        # and starting a report forgets the previous one: the failure report the error tells the user to inspect must survive
        from synthetic import recipe
        work = self.dir / 'work'
        work.mkdir()
        (work / 'results.jsonl').write_text('{"event": "run", "title": "the earlier run", "started": 1}\n')
        (work / 'report.html').write_text('<p>the earlier run</p>')
        with self.assertRaisesRegex(CheckError, 'oracle missing'):
            run_matrix(self.dir, 'unused-image', None, 0)
        for name in (ORACLE, UPGRADED_FROM_10):
            ready = self.dir / name
            ready.mkdir()
            (ready / 'synthetic-ready.json').write_text(json.dumps({'recipe': recipe()}))
            (ready / 'preservation.json').write_text('{}')
        stale = self.dir / VERSIONS[0][0]   # a fixture of an older recipe
        stale.mkdir()
        (stale / 'synthetic-ready.json').write_text(json.dumps({'fixture': VERSIONS[0][0], 'recipe': 'an older recipe'}))
        with self.assertRaisesRegex(CheckError, 'recipe changed'):
            run_matrix(self.dir, 'unused-image', VERSIONS[0][0], 0)
        self.assertEqual((work / 'report.html').read_text(), '<p>the earlier run</p>')
        self.assertIn('the earlier run', (work / 'results.jsonl').read_text())

    def test_an_error_that_stops_the_matrix_is_a_failed_check_in_the_report_unless_a_check_recorded_it(self):
        import adoption_report as report
        from unittest import mock
        import preservation
        for error, recorded_already, expected in ((OSError('docker went away'), False, 'OSError: docker went away'),
                                                  (CheckError('scan did not finish'), False, 'CheckError: scan did not finish'),
                                                  (CheckError('already recorded'), True, None)):
            with self.subTest(str(error)):
                root = self.dir / ('case-' + str(abs(hash(str(error)))))
                root.mkdir()
                if recorded_already:
                    error.recorded = True

                def stops(root_, image, only, port, recorder, error=error):
                    recorder.start('matrix')
                    recorder.begin('fx', 'matrix', '12.2')
                    recorder.where = ('fx', 'after scan')
                    raise error

                with mock.patch.object(preservation, '_run_matrix', stops), self.assertRaises(type(error)):
                    preservation.run_matrix(root, 'unused-image', None, 0)
                (row,) = report.load(root / 'work')[1]
                stopped = [c for c in row['checks'] if c['check'] == 'run stopped']
                self.assertEqual([(c['stage'], c['detail']) for c in stopped], [('after scan', expected)] if expected else [])
                self.assertIn('INCOMPLETE', (root / 'work' / 'report.html').read_text())   # the page is built however it ended

    def test_an_error_after_a_fixture_finished_is_not_charged_to_it(self):
        # the end-of-run summary of a run where some fixture failed, and the refusal at the start of the next fixture,
        # come after the last fixture's row: its passing page must stay passing
        import adoption_report as report
        from unittest import mock
        import preservation

        def two_fixtures_then_the_summary(root, image, only, port, recorder):
            recorder.start('matrix')
            for name, verdict in (('a', 'FAIL'), ('b', 'PASS')):
                recorder.begin(name, 'matrix', '12.2')
                recorder.where = (name, 'after scan')
                recorder.check(name, 'after scan', 'user accounts', verdict)
                recorder.row(name, 'matrix', '12.2', verdict)
            raise CheckError('a after adoption: user accounts')

        with mock.patch.object(preservation, '_run_matrix', two_fixtures_then_the_summary), self.assertRaises(CheckError):
            preservation.run_matrix(self.dir, 'unused-image', None, 0)
        rows = {r['fixture']: report.row_verdict(r) for r in report.load(self.dir / 'work')[1]}
        self.assertEqual(rows, {'a': 'FAIL', 'b': 'PASS'})
        self.assertFalse(any(c['check'] == 'run stopped' for r in report.load(self.dir / 'work')[1] for c in r['checks']))

    def test_the_matrix_skips_the_fresh_install_fixture(self):
        # A first-run install carries no seeds, so run_matrix skips it instead of raising
        # "lacks the database seeds" / "no completed baseline"; run.sh validates it live. The
        # skip fires before the fixture dir or its seeds.json is read, so neither need exist.
        from synthetic import recipe
        for name in (ORACLE, UPGRADED_FROM_10):
            ready = self.dir / name
            ready.mkdir()
            (ready / 'synthetic-ready.json').write_text(json.dumps({'recipe': recipe()}))
            (ready / 'preservation.json').write_text('{}')
        for fresh in sorted(FRESH_INSTALL):
            with self.subTest(fresh=fresh):
                run_matrix(self.dir, 'unused-image', fresh, 0)  # must not raise, must start no container
                self.assertFalse((self.dir / 'work').exists())   # no copy of it was made, and nothing started a report
                self.assertFalse((self.dir / fresh).exists())

    def test_the_matrix_records_each_comparison_and_a_check_that_raises_before_it_goes_on(self):
        import adoption_report as report
        from preservation import note, recorded
        recorder = report.Recorder(self.dir / 'work')
        recorder.start('matrix')
        self.assertEqual(note(recorder, 'fx', 'adoption', 'user accounts', []), [])
        self.assertEqual(note(recorder, 'fx', 'adoption', 'table digests', ['Peoples row lost', 'Chapters changed']),
                         ['Peoples row lost', 'Chapters changed'])
        self.assertEqual(recorded(recorder, 'fx', 'adoption', 'boot log', lambda value: value + 1, 41), 42)
        def refuses():
            raise CheckError('synthetic database integrity check failed')
        with self.assertRaisesRegex(CheckError, 'integrity'):
            recorded(recorder, 'fx', 'adoption', 'integrity_check', refuses)
        checks = report.load(self.dir / 'work')[1][0]['checks']
        self.assertEqual([(c['check'], c['verdict'], c['detail']) for c in checks],
                         [('user accounts', 'PASS', ''), ('table digests', 'FAIL', 'Peoples row lost; Chapters changed'),
                          ('boot log', 'PASS', ''), ('integrity_check', 'FAIL', 'synthetic database integrity check failed')])

    def test_every_release_maps_to_its_adopted_generation(self):
        self.assertEqual({version: GENERATIONS[version] for _, version, _ in VERSIONS},
                         {'10.11.8': '10.11.8', '10.11.9': '10.11.8', '10.11.10': '10.11.11',
                          '10.11.11': '10.11.11', '12.0': '12.0.0', '12.1': '12.1.0', '12.2': '12.2.0',
                          # 12.3 and 12.4 record 12.2's id set
                          '12.3': '12.2.0', '12.4': '12.2.0'})

    def test_the_12_2_to_12_4_paths_upgrade_from_their_contract_parents(self):
        paths = {name: parent for name, _, parent in VERSIONS}
        versions = {name: version for name, version, _ in VERSIONS}
        # The merged versions' guard (gl-1954) is 12.1 upgrading the 12.0 fixture's own database.
        self.assertEqual((versions[UPGRADED_FROM_12_0], paths[UPGRADED_FROM_12_0]), ('12.1', 'jellyfin-12.0'))
        # The 12.2, 12.3 and 12.4 upgrade routes derive from their contract parents (12.3 on the
        # fullest 12.2 route, 12.4 on that 12.3 one); each fresh install (FRESH_INSTALL) is a
        # first run of its release with no parent, the Debian-layout one included.
        self.assertEqual({name: paths[name] for name in paths
                          if name.startswith(('jellyfin-12.2', 'jellyfin-12.3', 'jellyfin-12.4'))
                          and name not in FRESH_INSTALL},
                         {'jellyfin-12.2-from-10': 'jellyfin-10.11.8', 'jellyfin-12.2-from-12': 'jellyfin-12.0',
                          'jellyfin-12.2-from-121': 'jellyfin-12.1-from-12',
                          'jellyfin-12.3-from-122': 'jellyfin-12.2-from-121', 'jellyfin-12.3-from-10': 'jellyfin-10.11.8',
                          'jellyfin-12.4-from-123': 'jellyfin-12.3-from-122', 'jellyfin-12.4-from-10': 'jellyfin-10.11.8'})
        self.assertEqual({name: (versions[name], paths[name]) for name in FRESH_INSTALL},
                         {'jellyfin-12.2-fresh': ('12.2', None), 'jellyfin-12.3-fresh': ('12.3', None),
                          'jellyfin-12.4-fresh': ('12.4', None), 'jellyfin-12.4-debian': ('12.4', None)})
        # Only the Debian-layout fixture is written in another layout, and it is a first run.
        from synthetic import DEBIAN, LAYOUTS
        self.assertEqual(LAYOUTS, {'jellyfin-12.4-debian': DEBIAN})
        self.assertEqual(DEBIAN, {'data': '/var/lib/jellyfin', 'config': '/etc/jellyfin',
                                  'cache': '/var/cache/jellyfin', 'log': '/var/log/jellyfin'})
        names = [name for name, _, _ in VERSIONS]
        self.assertTrue(all(names.index(parent) < names.index(name) for name, parent in paths.items() if parent))
        # The seeds' oracle and the real upgrade from 10.11 are the latest release's.
        self.assertEqual((versions[ORACLE], versions[UPGRADED_FROM_10]), ('12.4', '12.4'))
        self.assertEqual((paths[ORACLE], paths[UPGRADED_FROM_10]), ('jellyfin-12.3-from-122', 'jellyfin-10.11.8'))


class FreshInstallBuildTest(unittest.TestCase):
    """build() handling of a FRESH_INSTALL fixture: seeded through the API like any fixture,
    but with none of seed_database's aged states and no seeds.json, so run.sh (not the
    seed-driven matrix) validates it."""

    def setUp(self):
        import synthetic
        self.synthetic = synthetic
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "media").mkdir()  # already generated, so build() does not invoke ffmpeg

    def test_a_fresh_install_is_built_without_seeds(self):
        for name, version, _ in self.synthetic.VERSIONS:
            if name in FRESH_INSTALL:
                with self.subTest(fresh=name):
                    self.build_fresh(name, version)

    def build_fresh(self, fresh, version):
        api = MagicMock()
        api.login.return_value = api
        server = MagicMock()
        server.return_value.__enter__.return_value = api
        with patch.object(self.synthetic, "server", server), \
                patch.object(self.synthetic, "seed", return_value={"version": 1}) as seed, \
                patch.object(self.synthetic, "wait_for_live_members") as wait_for_live_members, \
                patch.object(self.synthetic, "seed_database") as seed_database, \
                patch.object(self.synthetic, "require_populated") as require_populated, \
                patch.object(self.synthetic, "require_layout") as require_layout, \
                patch("preservation.snapshot", return_value={}), \
                patch("preservation.validate"):
            self.synthetic.build(self.root, fresh, 0)
        config = self.root / fresh
        layout = self.synthetic.LAYOUTS.get(fresh)
        # Jellyfin runs in the fixture's layout, which the build then checks it used.
        self.assertEqual(server.call_args.kwargs, {"layout": layout})
        if layout:
            require_layout.assert_called_once_with(config / "data/jellyfin.db", layout)
        else:
            require_layout.assert_not_called()
        seed.assert_called_once()                       # seeded through its release's API
        seed_database.assert_not_called()               # but none of the aged stopped-DB states
        # 12.x keeps linked children in their own table, so the 10.11 wait would never end;
        # only seed_database needs it.
        wait_for_live_members.assert_not_called()
        # Every digest table must hold rows, bar those only seed_database fills.
        require_populated.assert_called_once_with(config / "data/jellyfin.db", synthetic_fixture.SEEDED_ONLY)
        self.assertFalse((config / "seeds.json").exists())
        ready = json.loads((config / "synthetic-ready.json").read_text())
        self.assertEqual(ready["fixture"], fresh)  # still a completed, usable fixture
        self.assertEqual(ready["version"], version)
        self.assertEqual(ready.get("layout"), layout)  # what run.sh reads (adoption_fixture_layout)


class FirstStartTest(unittest.TestCase):
    """synthetic.first_start: the round trip's release started once on a throwaway copy of each fixture of
    FIRST_STARTS, its log kept as the oracle only when the server came up."""

    def setUp(self):
        import synthetic
        self.synthetic = synthetic
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.out = self.root / "oracle/first-start-12.4"
        for name in synthetic.FIRST_STARTS:
            (self.root / name / "data").mkdir(parents=True)
            (self.root / name / "data/jellyfin.db").write_text(name)

    def first_start(self, fail=()):
        """first_start with a fake server that logs as the real one does, also when it never comes up (a
        fixture in `fail`); the (image, copy, its database) of each start."""
        started = []

        @contextmanager
        def server(image, config, media, name, port, ferrofin=False, layout=None):
            started.append((image, config.name, (config / "data/jellyfin.db").read_text()))
            (config.parent / (config.name + "-cache")).mkdir()
            try:
                if config.name.removeprefix("first-start-") in fail:
                    raise CheckError("synthetic server did not become ready")
                yield
            finally:
                (config.parent / (config.name + ".server.log")).write_text(f"{image} on {config.name}\n")

        with patch.object(self.synthetic, "server", server):
            self.synthetic.first_start(self.root, 0)
        return started

    def test_each_fixture_gets_one_start_on_a_copy_kept_only_as_its_log(self):
        fixtures = self.synthetic.FIRST_STARTS
        self.assertEqual(self.first_start(),
                         [("jellyfin/jellyfin:12.4", f"first-start-{name}", name) for name in fixtures])
        for name in fixtures:
            self.assertEqual((self.out / f"{name}.server.log").read_text(),
                             f"jellyfin/jellyfin:12.4 on first-start-{name}\n")
            self.assertEqual((self.root / name / "data/jellyfin.db").read_text(), name)   # the fixture untouched
        self.assertEqual(list((self.root / "work").iterdir()), [])   # no copy, cache or log left behind
        self.assertEqual(self.first_start(), [])   # a later build starts none again

    def test_a_start_that_fails_keeps_no_log_and_is_made_again(self):
        first, failing, *rest = self.synthetic.FIRST_STARTS
        with self.assertRaises(CheckError):
            self.first_start(fail={failing})
        self.assertTrue((self.out / f"{first}.server.log").exists())
        self.assertFalse((self.out / f"{failing}.server.log").exists())
        self.assertTrue((self.root / "work" / f"first-start-{failing}.server.log").exists())   # to look into
        self.assertEqual([copy for _, copy, _ in self.first_start()],
                         [f"first-start-{name}" for name in [failing, *rest]])
        self.assertTrue((self.out / f"{failing}.server.log").exists())


class DailyTasksTest(unittest.TestCase):
    """The servers under test start no task at a time of day: the trigger file synthetic.server gives Ferrofin before
    its first start, and metadata.require_no_daily_tasks on the running server."""

    def files_at_start(self, ferrofin):
        """The configuration directory's files when docker starts the container of synthetic.server."""
        import synthetic
        with tempfile.TemporaryDirectory() as tmp:
            config, seen = Path(tmp) / "f", []
            (config / "config").mkdir(parents=True)

            def run(command, **_):
                if command[:2] == ["docker", "run"]:
                    seen.extend((path.name, path.read_text()) for path in (config / "config").iterdir())

            with patch.object(synthetic.subprocess, "run", run), patch.object(synthetic, "Api"), \
                    synthetic.server("img", config, Path(tmp) / "m", "n", 0, ferrofin=ferrofin):
                pass
            return dict(seen)

    def test_ferrofin_starts_with_no_trigger_for_its_daily_tasks(self):
        files = self.files_at_start(ferrofin=True)
        self.assertEqual(list(files), ["task_triggers.json"])
        self.assertEqual(json.loads(files["task_triggers.json"]), {
            "IntroSkipperDetectSegmentsTask": [], "RefreshChapterImages": [], "RefreshTrickplayImages": []})

    def test_jellyfin_builds_a_fixture_with_its_own_triggers(self):
        self.assertEqual(self.files_at_start(ferrofin=False), {})

    def test_a_task_that_starts_at_a_time_of_day_is_refused_by_name(self):
        import metadata
        quiet = [{"Key": "None"}, {"Key": "Cleared", "Triggers": []},
                 {"Key": "Interval", "Triggers": [{"Type": "IntervalTrigger"}, {"Type": "StartupTrigger"}]}]
        metadata.require_no_daily_tasks(quiet)
        with self.assertRaisesRegex(CheckError, "start at a time of day: Nightly, Weekly;"):
            metadata.require_no_daily_tasks([
                *quiet, {"Key": "Weekly", "Triggers": [{"Type": "WeeklyTrigger"}]},
                {"Key": "Nightly", "Triggers": [{"Type": "IntervalTrigger"}, {"Type": "DailyTrigger"}]}])

    def test_the_matrix_and_the_upgrade_check_every_server_they_start(self):
        for script in ("preservation.py", "upgrade.py"):
            with self.subTest(script=script):
                source = (Path(__file__).parent.parent / script).read_text()
                self.assertGreater(source.count("ferrofin=True) as api:"), 0)
                self.assertEqual(source.count("ferrofin=True) as api:"), source.count("require_no_daily_tasks("))


class LayoutTest(unittest.TestCase):
    """synthetic.mounts and require_layout: Jellyfin given another layout, and the proof it used it."""

    def setUp(self):
        import synthetic
        self.synthetic = synthetic
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_the_image_layout_mounts_config_and_cache_only(self):
        config, cache = self.root / "f", self.root / "f-cache"
        self.assertEqual(self.synthetic.mounts(config, cache), ["-v", f"{config}:/config", "-v", f"{cache}:/cache"])

    def test_a_layout_mounts_each_directory_apart_and_names_it_to_jellyfin(self):
        config, cache = self.root / "f", self.root / "f-cache"
        config.mkdir()
        args = self.synthetic.mounts(config, cache, self.synthetic.DEBIAN)
        volumes = [args[i + 1] for i, arg in enumerate(args) if arg == "-v"]
        env = [args[i + 1] for i, arg in enumerate(args) if arg == "-e"]
        self.assertEqual(volumes, [f"{config}:/var/lib/jellyfin", f"{config}/config:/etc/jellyfin",
                                   f"{cache}:/var/cache/jellyfin", f"{config}/log:/var/log/jellyfin"])
        self.assertEqual(env, ["JELLYFIN_DATA_DIR=/var/lib/jellyfin", "JELLYFIN_CONFIG_DIR=/etc/jellyfin",
                               "JELLYFIN_CACHE_DIR=/var/cache/jellyfin", "XDG_CACHE_HOME=/var/cache/jellyfin",
                               "JELLYFIN_LOG_DIR=/var/log/jellyfin"])
        # The mount sources exist before docker runs, so docker does not make them as root.
        self.assertTrue((config / "config").is_dir() and (config / "log").is_dir())
        self.assertNotIn("/config", [volume.split(":")[1] for volume in volumes])

    def test_ferrofin_never_boots_in_a_layout(self):
        with self.assertRaises(ValueError):
            with self.synthetic.server("img", self.root / "f", self.root / "m", "n", 0, ferrofin=True,
                                       layout=self.synthetic.DEBIAN):
                pass

    def database(self, root, profiles):
        db = self.root / "jellyfin.db"
        db.unlink(missing_ok=True)
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.executescript('CREATE TABLE BaseItems (Type TEXT, Path TEXT); CREATE TABLE ImageInfos (Path TEXT);')
            conn.execute("INSERT INTO BaseItems VALUES ('MediaBrowser.Controller.Entities.AggregateFolder', ?)", (root,))
            conn.executemany("INSERT INTO ImageInfos VALUES (?)", [(path,) for path in profiles])
        return db

    def test_a_fixture_written_in_its_layout_passes(self):
        db = self.database("/var/lib/jellyfin/root", ["/etc/jellyfin/users/a/profile.png"])
        self.synthetic.require_layout(db, self.synthetic.DEBIAN)

    def test_a_fixture_written_in_the_image_layout_fails(self):
        for root, profiles in (("/config/root", ["/etc/jellyfin/users/a/profile.png"]),
                               ("/var/lib/jellyfin/root", ["/config/config/users/a/profile.png"]),
                               ("/var/lib/jellyfin/root", [])):
            with self.subTest(root=root, profiles=profiles):
                with self.assertRaisesRegex(CheckError, "layout was not used"):
                    self.synthetic.require_layout(self.database(root, profiles), self.synthetic.DEBIAN)


if __name__ == '__main__':
    unittest.main()
