"""routes.sh against the fixtures gates/adoption builds: there is a route for every fixture, and each names a
fixture build-fixtures.sh builds, the generation Ferrofin adopts it as, the log of Jellyfin's own first start
on its source that build-fixtures.sh writes, the directories Ferrofin runs in, its kind and the layout Jellyfin
returns to, which its name carries when it is not the image's, so a fixture can have a route for each; and so does
the way a route goes through PostgreSQL."""

from pathlib import Path
import subprocess
import sys
import unittest

ROUNDTRIP = Path(__file__).resolve().parent.parent
sys.path.append(str(ROUNDTRIP.parent / "adoption"))
import messy  # noqa: E402
from preservation import GENERATIONS  # noqa: E402
import scale  # noqa: E402
from synthetic import DEBIAN, FIRST_STARTS, LAYOUTS, RETURN_RELEASE, VERSIONS  # noqa: E402

#: The copies messy.py and scale.py derive, {fixture: (source, kind)}.
DERIVED = {**{name: (source, "messy") for name, source, _ in messy.DERIVED}, scale.DERIVED[0]: (scale.DERIVED[1], "scale")}
#: The layouts a route can return Jellyfin to (run.sh): its image's, and the Debian package's.
RETURNS = ("docker", "debian")
#: How a route can go through PostgreSQL (run.sh), as its name ends then.
POSTGRES = {"": "", "direct": "-postgres", "steps": "-postgres-steps"}


def routes():
    """[(route, fixture, generation, first start, data directory, configuration directory, kind, return layout,
    way through PostgreSQL)], as run.sh reads them: a record without the last one stays on SQLite."""
    printed = subprocess.run(["bash", "-c", '. "$1"; printf "%s\\n" "${ROUNDTRIP_ROUTES[@]}"', "_",
                              str(ROUNDTRIP / "routes.sh")], check=True, capture_output=True, text=True).stdout
    return [tuple([*line.split("|"), ""][:9]) for line in printed.splitlines()]


def moved_dirs():
    """(data, configuration): the directories gates/adoption/run.sh adopts a fixture of another layout into."""
    printed = subprocess.run(["bash", "-c", '. "$1"; printf "%s\\n" "$ADOPTION_MOVED_DATA" "$ADOPTION_MOVED_CONFIG"', "_",
                              str(ROUNDTRIP.parent / "adoption" / "lib.sh")], check=True, capture_output=True, text=True).stdout
    return tuple(printed.split())


def debian_dirs():
    """{data, config, cache, log}: the directories gates/roundtrip/lib.sh returns Jellyfin to on a debian route."""
    printed = subprocess.run(["bash", "-c", '. "$1"; printf "%s\\n" "$RT_DEBIAN_DATA" "$RT_DEBIAN_CONFIG" '
                              '"$RT_DEBIAN_CACHE" "$RT_DEBIAN_LOG"', "_", str(ROUNDTRIP / "lib.sh")],
                             check=True, capture_output=True, text=True).stdout
    return dict(zip(("data", "config", "cache", "log"), printed.split()))


class Routes(unittest.TestCase):
    def check_route(self, route, fixture, generation, first_start, ran_at, config_at, kind, returns, database):
        """One route's record holds for the fixture it names."""
        built = {name: (version, parent) for name, version, parent in VERSIONS}
        self.assertIn(returns, RETURNS)
        # named for its source, and for its return when that is not to the image's layout
        name = fixture.removeprefix("jellyfin-")
        self.assertEqual(route, (name if returns == "docker" else f"{name}-to-{returns}") + POSTGRES[database])
        source, expected_kind = DERIVED.get(fixture, (fixture, "path"))
        self.assertEqual(kind, expected_kind)
        version, _ = built[source]
        self.assertEqual(generation, GENERATIONS[version])
        if source in FIRST_STARTS:
            self.assertEqual(first_start, f"oracle/first-start-{RETURN_RELEASE}/{source}")
        else:
            # a fixture of that release whose build was its first start on the source, or the
            # source itself when it is one: what it ran there, the source's history records
            release, parent = built[first_start]
            self.assertEqual(release, RETURN_RELEASE)
            self.assertIn(source, (parent, first_start))
        self.assertTrue(ran_at.startswith("/"))
        # a fixture Jellyfin wrote in another layout runs with its configuration apart, as a
        # package migration leaves it; every other one in its data directory
        if fixture in LAYOUTS:   # where the adoption gate adopts it (gates/adoption/lib.sh ADOPTION_MOVED_*)
            self.assertEqual((ran_at, config_at), moved_dirs())
        else:
            self.assertEqual(config_at, "-")

    def test_each_route_returns_to_jellyfin_s_own_first_start_on_its_source(self):
        for route in routes():
            if route[6] == "native":
                continue   # test_the_native_route_has_no_fixture_and_returns_to_a_fresh_install
            with self.subTest(route=route[0]):
                self.check_route(*route)

    def test_a_fixture_can_have_a_route_for_each_layout_jellyfin_returns_to(self):
        # the Debian-layout fixture's route back to the image's layout, and a second one back to the package's
        route, *fields, _, _ = next(record for record in routes() if record[1] in LAYOUTS and record[7] == "docker")
        self.check_route(f"{route}-to-debian", *fields, "debian", "")
        with self.assertRaises(AssertionError):   # the second named for its source alone, as the first is
            self.check_route(route, *fields, "debian", "")

    def test_an_adopted_and_a_native_database_return_from_postgresql_at_once_and_an_adopted_one_in_steps(self):
        through = [(route[6], route[8]) for route in routes() if route[8]]
        self.assertEqual(sorted(through), [("native", "direct"), ("path", "direct"), ("path", "steps")])

    def test_the_debian_layout_is_the_one_the_adoption_gate_models_the_package_with(self):
        self.assertEqual(debian_dirs(), DEBIAN)

    def test_the_native_route_has_no_fixture_and_returns_to_a_fresh_install(self):
        native = [route for route in routes() if route[6] == "native"]
        record = ("-", "-", f"jellyfin-{RETURN_RELEASE}-fresh", "/data", "-", "native", "docker")
        self.assertEqual(native, [("native", *record, ""), ("native-postgres", *record, "direct")])
        # the fresh install of the release every route returns to: the history its export records
        self.assertIn((f"jellyfin-{RETURN_RELEASE}-fresh", RETURN_RELEASE, None), VERSIONS)

    def test_every_fixture_build_fixtures_sh_builds_is_a_route(self):
        fixtures = {route[1] for route in routes() if route[6] != "native"}
        self.assertEqual(fixtures, {name for name, _, _ in VERSIONS} | set(DERIVED))

    def test_every_kind_is_one_the_report_records(self):
        import adoption_report
        for route in routes():
            with self.subTest(route=route[0]):
                self.assertEqual(adoption_report.kind_of(route[6]), route[6])

    def test_routes_are_named_once(self):
        names = [route[0] for route in routes()]
        self.assertEqual(len(names), len(set(names)))

    def test_every_older_fixture_no_fixture_of_the_release_upgrades_gets_a_first_start(self):
        self.assertEqual(FIRST_STARTS, (
            "jellyfin-10.11.9", "jellyfin-10.11.10", "jellyfin-10.11.11", "jellyfin-12.0",
            "jellyfin-12.1-from-10", "jellyfin-12.1-from-12", "jellyfin-12.2-from-10", "jellyfin-12.2-from-12",
            "jellyfin-12.2-from-121", "jellyfin-12.2-fresh", "jellyfin-12.3-from-10", "jellyfin-12.3-fresh"))


if __name__ == "__main__":
    unittest.main()
