#!/usr/bin/env python3
"""What Jellyfin may change in a round trip's database without failing the row diff (checks_db.py rows), each
entry with its cause (stdlib only).

Jellyfin runs on the export in windows, and checks_db.py compares a copy of its database taken at the end of each
window with the one taken at its start:

    start      the export as written, to Jellyfin started and its startup tasks finished
    capture    to the gate's playlist refresh, answers, Live TV check (with its guide refresh), probes and list of
               backups done (the gate's own requests)
    scan       to its library scan completed and its queued work finished
    stop       to Jellyfin stopped: after the scan, the gate's answers again; on the scale route, all it did after
               its start
    restart    to Jellyfin started a second time and its startup tasks finished
    refresh    from after its answers there to a full metadata refresh of every library completed (api.py
               refresh-libraries): Jellyfin's own save of every item

Every row a window added, removed or changed must be explained by an entry, or the window's check fails and
names it. An entry is a Rule: its name, the windows it applies in, the table, the change (added, removed or changed), for
a changed row the columns it may change (within a relative tolerance, for a number; or, for a JSON object such as
BaseItems.Data, only in the keys it names), the rows it applies to
(`where`: (column, a regular expression the whole value must match) pairs, read from the row before a change or
removal and after an addition; in a table with an ItemId, ITEM_TYPE also names the BaseItems Type of the row's
item), for a changed row the values a covered column may take (`becomes`, a regular expression the new value must
match; both patterns match the value as str() writes it, a blob as b'...' and NULL as None), its kind and its cause:

    timestamp    a stamp or a key Jellyfin writes anew whenever it saves or refreshes a row, whatever changed
    session      what signing in or presenting a token writes
    gate         what the gate's own requests write
    checked      a change another of the gate's checks judges one by one
    jellyfin-alone
                 what Jellyfin does to its own rows when the gate asks: the Jellyfin release alone, on a copy of the
                 fixture with no Ferrofin in between, makes the same change (README.md, "Controls"), its cause naming
                 that run ("Jellyfin <version> alone")
    allowlisted  a difference the owner decided to accept, or an audit verdict (gl-1573 adds these), its cause
                 naming the issue that decided it (gl-<iid>)

A changed row is explained when every column it changed is covered by an entry that applies to it. The entries
are checked before a run (`allowlist.py check --schema FILE`, run.sh and the gate's tests): each has a name of
its own, names a table and columns Jellyfin's schema has, a window, a change and a kind this file knows, and a
cause (an allowlisted one citing its issue, a jellyfin-alone one the run of Jellyfin alone); a tolerance only on a
numeric column, JSON keys only on a text one, `becomes` only on a changed row. Exit status 0 when every entry holds;
1 with a line per problem.
"""

import argparse
from contextlib import closing
from dataclasses import dataclass
import json
import re
import sqlite3
import sys
import uuid

WINDOWS = ("start", "capture", "scan", "stop", "restart", "refresh")
CHANGES = ("added", "removed", "changed")
KINDS = ("timestamp", "session", "gate", "checked", "jellyfin-alone", "allowlisted")
#: The windows the gate's own requests run in: its playlist refresh, answers, Live TV check, probes and list of
#: backups, and its answers again after the scan.
GATE_WINDOWS = ("capture", "stop")
#: The windows in which Jellyfin saves and refreshes items: its first start's and the full refresh; its second start
#: itself must touch none.
SAVES = ("start", "capture", "scan", "stop", "refresh")
#: What `where` may name beside a table's own columns, in a table with an ItemId: the BaseItems Type of the row's item
#: (None, matching no pattern but one that takes it, when no copy holds that item).
ITEM_TYPE = "ItemType"
#: A playlist's stored type, as a pattern.
PLAYLIST = re.escape("MediaBrowser.Controller.Playlists.Playlist")
#: The namespace of the other stored types, and a video's (a movie, an episode, or an extra or part), as patterns.
ENTITIES = re.escape("MediaBrowser.Controller.Entities")
VIDEO = rf"{ENTITIES}\.(Movies\.Movie|TV\.Episode|Video)"
#: The ids messy.py gives the people rows it seeds whose names differ from another's only in case (case_duplicates,
#: gates/adoption/synthetic_fixture.py seed_id), as a pattern of any spelling: with dashes or without, in any case.
MESSY_PEOPLE = "(?i)" + "|".join(
    str(uuid.uuid5(uuid.NAMESPACE_URL, f"ferrofin:adoption:synthetic:messy-case-people-{label}")).replace("-", "-?")
    for label in ("ascii", "unicode-capital", "unicode-small"))
#: The id Jellyfin derives from the path of the fixtures' "Synthetic linked collection", the box set seeded with legacy
#: members (gates/adoption/synthetic_fixture.py seed_database, step 4), as a pattern of any spelling.
SEEDED_BOX_SET = "(?i)341eef04-?c18a-?3a5e-?8c6f-?e7cb338ec67d"
#: The run every refresh window's jellyfin-alone entry rests on (README.md, "Controls").
ALONE = ("Jellyfin 12.4 alone (README.md's \"Jellyfin alone\" control, on a copy of every route's fixture but the scale "
         "one's, 12.4-fresh standing for the native and Debian-layout routes)")


@dataclass(frozen=True)
class Rule:
    """One allowlist entry (the module's docstring); `name` names it in the row diff's files, so it stays the same
    when entries are added or moved."""

    name: str
    windows: tuple
    table: str
    change: str
    kind: str
    cause: str
    columns: tuple = ()
    where: tuple = ()
    within: float = None
    keys: tuple = ()
    becomes: str = None

    def applies(self, window, table, change, row):
        """Whether the entry applies to a change of this kind to `row` ({column: value}) in this window."""
        return (window in self.windows and table == self.table and change == self.change
                and all(re.fullmatch(pattern, str(row.get(column))) for column, pattern in self.where))

    def covers(self, column, before, after):
        """Whether the entry lets `column` go from `before` to `after`."""
        if column not in self.columns:
            return False
        if self.becomes is not None and not re.fullmatch(self.becomes, str(after)):
            return False
        if self.keys:   # some named key changed, and only named keys: a mere rewrite is no stamp's doing
            old, new = json_object(before), json_object(after)
            if old is None or new is None:
                return False
            moved = {k for k in set(old) | set(new) if old.get(k, MISSING) != new.get(k, MISSING)}
            return bool(moved) and moved <= set(self.keys)
        if self.within is None:
            return True
        if not all(isinstance(v, (int, float)) for v in (before, after)):
            return False
        return abs(after - before) <= self.within * abs(before)


#: A JSON key one side of a change lacks.
MISSING = object()


def json_object(raw):
    """A stored JSON object (BaseItems.Data) as a dict; None for anything else."""
    try:
        found = json.loads(raw) if isinstance(raw, str) else None
    except ValueError:
        return None
    return found if isinstance(found, dict) else None


RULES = (
    Rule("saved", SAVES, "BaseItems", "changed", "timestamp", columns=("DateLastSaved",),
         cause="LibraryManager.UpdateItemsAsync stamps DateLastSaved on every save, whatever changed "
               "(Emby.Server.Implementations/Library/LibraryManager.cs:2667,2671), as ProviderManager.SaveMetadataAsync "
               "does after a metadata saver wrote (MediaBrowser.Providers/Manager/ProviderManager.cs:833,849). It covers "
               "guide programmes too, where the owner accepted that Jellyfin saves every one on each guide refresh "
               "and Ferrofin only a changed one (gl-1628)"),
    Rule("saved-in-data", SAVES, "BaseItems", "changed", "timestamp", columns=("Data",), keys=("DateLastSaved",),
         cause="Data is the whole item serialized (Jellyfin.Server.Implementations/Item/BaseItemMapper.cs:268), its "
               "DateLastSaved with it, which every save stamps as above"),
    Rule("refreshed", SAVES, "BaseItems", "changed", "timestamp", columns=("DateLastRefreshed",),
         cause="MetadataService.RefreshMetadata stamps DateLastRefreshed on every refresh whose providers ran "
               "(MediaBrowser.Providers/Manager/MetadataService.cs:223)"),
    Rule("image-id", SAVES, "BaseItemImageInfos", "changed", "timestamp", columns=("Id",),
         cause="every save of an item gives each of its image rows a new Id (Jellyfin.Server.Implementations/Item/"
               "BaseItemMapper.cs:455, MapImageToEntity); checks_db.py pairs the rows by item, type and path"),
    Rule("gate-sign-in", GATE_WINDOWS, "Users", "changed", "gate", columns=("LastLoginDate", "LastActivityDate", "RowVersion"),
         where=(("Username", "roundtrip-(user|passwordless)"),),
         cause="answers.py signs in each account the usage stage made (GATE_USERS), and a sign-in stamps both dates "
               "(Jellyfin.Server.Implementations/Users/UserManager.cs:657-662); every save of a user counts up its "
               "RowVersion (src/Jellyfin.Database/Jellyfin.Database.Implementations/Entities/User.cs:343-345, called from "
               "JellyfinDbContext.cs:314-322)"),
    Rule("user-activity", GATE_WINDOWS, "Users", "changed", "session", columns=("LastActivityDate", "RowVersion"),
         cause="a request with an account's token stamps the account's LastActivityDate, at most once a minute, and "
               "saves it, which counts up its RowVersion (Emby.Server.Implementations/Session/SessionManager.cs:263-273, "
               "User.cs:343-345): smoke.sh probes through the probed account's own web session"),
    Rule("device-activity", GATE_WINDOWS, "Devices", "changed", "session",
         columns=("DateLastActivity", "AppVersion", "DeviceName"),
         cause="a request with a device's token stamps its DateLastActivity when the last is over 3 minutes old, and "
               "takes the request's app version and device name, then saves the row (Jellyfin.Server.Implementations/"
               "Security/AuthorizationContext.cs:158-188, Devices/DeviceManager.cs:224-229): smoke.sh presents a web "
               "session's token with its own client headers"),
    Rule("gate-device-gone", GATE_WINDOWS, "Devices", "removed", "gate", where=(("DeviceId", "roundtrip-.*"),),
         cause="answers.py signs each account in GATE_USERS in from its own device (answers.DEVICE_ID), and a sign-in "
               "logs out that device's earlier tokens, deleting their rows (Emby.Server.Implementations/Session/"
               "SessionManager.cs:1789-1802)"),
    Rule("gate-device-new", GATE_WINDOWS, "Devices", "added", "gate", where=(("DeviceId", "roundtrip-.*"),),
         cause="each of answers.py's sign-ins creates its device row (Emby.Server.Implementations/Session/"
               "SessionManager.cs:1810)"),
    Rule("gate-sign-in-log", GATE_WINDOWS, "ActivityLogs", "added", "gate",
         where=(("Type", "AuthenticationSucceeded|AuthenticationFailed"), ("Name", r".*\broundtrip-(user|passwordless)\b.*")),
         cause="Jellyfin logs each sign-in, failed or not (Jellyfin.Server.Implementations/Events/Consumers/Security/"
               "Authentication{Succeeded,Failed}Logger.cs): answers.py signs in each account in GATE_USERS, the one "
               "with a password first with a wrong one"),
    Rule("session-log", GATE_WINDOWS, "ActivityLogs", "added", "session", where=(("Type", "SessionStarted|SessionEnded"),),
         cause="Jellyfin logs each session it starts or ends (Jellyfin.Server.Implementations/Events/Consumers/Session/"
               "Session{Started,Ended}Logger.cs); a request from a client and device it holds no session for starts "
               "one (Emby.Server.Implementations/Session/SessionManager.cs:500-511): the answers' sign-ins and "
               "smoke.sh's requests"),
    Rule("playlist-collage", ("capture",), "BaseItemImageInfos", "changed", "jellyfin-alone", columns=("DateModified",),
         where=((ITEM_TYPE, PLAYLIST), ("ImageType", "0")),
         cause="the gate's full metadata refresh of every playlist (api.py refresh-playlists) has Jellyfin draw its "
               "collage again whatever drew it, as long as the image is a file in the playlist's own metadata folder "
               "(Emby.Server.Implementations/Images/BaseDynamicImageProvider.cs:79-123), and date the row by the new "
               "file (Emby.Server.Implementations/Library/LibraryManager.cs:2641-2644): Jellyfin 12.4 alone does "
               "the same to every playlist of the 10.11.8 and 12.4-from-123 fixtures"),
    Rule("playlist-runtime", ("capture",), "BaseItems", "changed", "jellyfin-alone", columns=("RunTimeTicks",),
         where=(("Type", PLAYLIST), ("Name", "Synthetic (linked|path-less) playlist"), ("RunTimeTicks", "80000000")),
         becomes="[1-9][0-9]*",   # a sum of the members' runtimes, never none
         cause="the same full refresh sums the runtimes of a playlist's linked members into its own "
               "(MediaBrowser.Providers/Manager/MetadataService.cs:150, 360-363, 440-453, 485-503; "
               "MediaBrowser.Providers/Playlists/PlaylistMetadataService.cs:55-56; "
               "MediaBrowser.Controller/Playlists/Playlist.cs:79), and the fixtures' Jellyfin left these two seeded "
               "playlists with a runtime that is not that sum, which Ferrofin kept: Jellyfin 12.4 alone changes the "
               "same two rows the same way on the 10.11.8 and 12.4-from-123 fixtures. Every other playlist's runtime "
               "is judged, the ones Ferrofin made or emptied among them"),
    Rule("library-collage", ("refresh",), "BaseItemImageInfos", "changed", "jellyfin-alone", columns=("DateModified",),
         where=((ITEM_TYPE, rf"{ENTITIES}\.(CollectionFolder|PhotoAlbum)"), ("ImageType", "0")),
         cause="a full refresh runs the dynamic image providers among its metadata providers, so a library's and a "
               "photo album's collage is drawn again whatever drew it, as long as the image is a file in its own "
               "metadata folder (Emby.Server.Implementations/Images/CollectionFolderImageProvider.cs, "
               "PhotoAlbumImageProvider.cs, BaseDynamicImageProvider.cs:26, 79-123), and the row is dated by the new "
               f"file (Emby.Server.Implementations/Library/LibraryManager.cs:2641-2644): {ALONE} does the same to "
               "every library and photo album on each fixture"),
    Rule("probe-bitrate", ("refresh",), "BaseItems", "changed", "jellyfin-alone", columns=("TotalBitrate",),
         # from 100000 up: the old releases' 192000 audio estimate in the sum; 12.4's own values are far below
         where=(("Type", VIDEO), ("TotalBitrate", "[1-9][0-9]{5,}")), becomes="[1-9][0-9]*",
         cause="a full refresh probes every video again and stores its bitrate as Jellyfin 12.4's probe gives it "
               "(MediaBrowser.Providers/MediaInfo/FFProbeVideoInfo.cs:204; MediaBrowser.MediaEncoding/Probing/"
               "ProbeResultNormalizer.cs:253-289), where the releases that built the fixtures stored the streams' "
               f"sum with an audio estimate (192825 against 825 on the template file): {ALONE} changes the same rows "
               "the same way on each fixture but the fresh install, whose first scan stored 12.4's value"),
    *(Rule(f"probe-{name}-streams", ("refresh",), "MediaStreamInfos", "changed", "jellyfin-alone", columns=columns,
           becomes="None", where=((ITEM_TYPE, rf"{VIDEO}|{ENTITIES}\.Audio\.Audio"), ("StreamType", stream_type)),
           cause="the same probe saves each stream as Jellyfin 12.4 maps it (Jellyfin.Server.Implementations/Item/"
                 "MediaStreamRepository.cs:194-240), NULL where its probe gives nothing: a video stream's bitrate, "
                 "which it does not estimate (ProbeResultNormalizer.cs:261-284), and an HDR stream's colour primaries "
                 "and transfer; an audio or subtitle stream's size, level and AVC flag; where the fixtures' releases "
                 f"stored 0 or a value. A 12.4 fresh install stores the same NULLs from its first scan, and {ALONE} "
                 "changes the same rows the same way on each other fixture")
      for name, stream_type, columns in (("video", "1", ("BitRate", "ColorPrimaries", "ColorTransfer", "IsAvc")),
                                         ("other", "[02]", ("Height", "IsAvc", "Level", "Width")))),
    Rule("extra-from-owner", ("refresh",), "BaseItems", "changed", "jellyfin-alone",
         columns=("CommunityRating", "Genres", "InheritedParentalRatingSubValue", "InheritedParentalRatingValue",
                  "OfficialRating", "Overview"),
         where=(("ExtraType", "[0-9]+"), ("OfficialRating", "None"), ("CustomRating", "None"),
                ("InheritedParentalRatingValue", "None"), ("InheritedParentalRatingSubValue", "None")),
         cause="a full refresh of a video refreshes its extras and copies its title metadata onto each "
               "(MediaBrowser.Controller/Entities/BaseItem.cs:1690-1706, 2829-2896), which then scores the extra's "
               "parental rating from it (2968-2995); no scan of the fixtures did, as upstream copies before the "
               "owner's own metadata is read (the order gl-1595 records), and Ferrofin kept the extra as it was. "
               f"{ALONE} fills the same extra the same way on each fixture (on 10.11.11-messy already at its scan, "
               "whose messy extras change the owner's set). An extra with a rating or a score of its own is judged"),
    Rule("extra-genres", ("refresh",), "ItemValuesMap", "added", "jellyfin-alone",
         where=((ITEM_TYPE, rf"{ENTITIES}\.Video"),),
         cause=f"the genres that copy gives an extra (extra-from-owner): {ALONE} adds the same rows (on "
               "10.11.11-messy at its scan)"),
    Rule("season-premiere", ("refresh",), "BaseItems", "changed", "jellyfin-alone", columns=("PremiereDate", "ProductionYear"),
         where=(("Type", rf"{ENTITIES}\.TV\.Season"), ("PremiereDate", "None")),
         cause="a full refresh of a season dates it by its episodes' earliest premiere (MediaBrowser.Providers/Manager/"
               "MetadataService.cs:413-415, 462-466, 543-579; MediaBrowser.Providers/TV/SeasonMetadataService.cs:46), "
               f"which no scan of an unchanged season does: {ALONE} dates the same seasons the same way on each fixture"),
    Rule("artist-genres", ("refresh",), "BaseItems", "changed", "jellyfin-alone", columns=("Genres",),
         where=(("Type", rf"{ENTITIES}\.Audio\.MusicArtist"), ("Genres", "")),
         cause="a full refresh of an artist takes its genres from its albums (MediaBrowser.Providers/Manager/"
               "MetadataService.cs:413-415, 467-470, 581-610; MediaBrowser.Providers/Music/ArtistMetadataService.cs:43), "
               f"which no scan of an unchanged artist does: {ALONE} gives the same artists the same genres on each "
               "fixture"),
    Rule("artist-genre-links", ("refresh",), "ItemValuesMap", "added", "jellyfin-alone",
         where=((ITEM_TYPE, rf"{ENTITIES}\.Audio\.MusicArtist"),),
         cause=f"the genres that gives an artist (artist-genres): {ALONE} adds the same rows on each fixture"),
    Rule("book-overview", ("refresh",), "BaseItems", "changed", "jellyfin-alone", columns=("Overview",),
         where=(("Type", rf"{ENTITIES}\.Book"), ("Overview", "None")),
         cause="a full refresh runs a book's OPF reader whatever the file's time (MediaBrowser.Providers/Books/"
               "OpenPackagingFormat/OpfProvider.cs:17, an item change monitor no scan of an unchanged file runs), "
               "which the releases that built the fixtures did not have: the book's description and its author. "
               f"{ALONE} reads the same book the same way on each fixture but the fresh install, whose first scan "
               "read it"),
    Rule("book-author", ("refresh",), "BaseItems", "added", "jellyfin-alone",
         where=(("Type", rf"{ENTITIES}\.Person"), ("Name", "Synthetic Author")),
         cause=f"the author that reader names, a person of its own (book-overview): {ALONE} adds the same person"),
    Rule("book-author-name", ("refresh",), "Peoples", "added", "jellyfin-alone",
         where=(("Name", "Synthetic Author"), ("PersonType", "Author")),
         cause=f"the same author's name (book-overview): {ALONE} adds the same row"),
    Rule("book-author-link", ("refresh",), "PeopleBaseItemMap", "added", "jellyfin-alone",
         where=((ITEM_TYPE, rf"{ENTITIES}\.Book"),),
         cause=f"the same author linked to the book (book-overview): {ALONE} adds the same row"),
    Rule("track-people", ("refresh",), "PeopleBaseItemMap", "added", "jellyfin-alone",
         where=((ITEM_TYPE, rf"{ENTITIES}\.Audio\.Audio"),),
         cause="a full refresh probes every track again and saves its artists and album artists as its people "
               "(MediaBrowser.Providers/MediaInfo/AudioFileProber.cs:205-341), which the releases that built the "
               f"fixtures did not: {ALONE} links the same people to the same tracks on each fixture but the fresh "
               "install, whose first scan linked them"),
    Rule("folder-ancestors", ("refresh",), "AncestorIds", "added", "jellyfin-alone",
         where=((ITEM_TYPE, rf"{ENTITIES}\.Folder"),),
         cause="a full refresh of a library refreshes and saves each of its folders (MediaBrowser.Providers/Manager/"
               "ProviderManager.cs:1249-1257), whose ancestors include the library itself (MediaBrowser.Controller/"
               f"Entities/BaseItem.cs:2943-2946), and no scan saves an unchanged folder: {ALONE} adds the same rows "
               "on each fixture"),
    Rule("messy-people-links", ("refresh",), "PeopleBaseItemMap", "removed", "jellyfin-alone",
         where=(("PeopleId", MESSY_PEOPLE),),
         cause="the messy fixtures link a movie to people rows whose names differ from another's only in case, a "
               "shape no API makes (gates/adoption/messy.py case_duplicates); a full refresh of the movie saves its "
               "people as its NFO names them (MediaBrowser.Providers/Manager/MetadataService.cs:320-325; "
               "Jellyfin.Server.Implementations/Item/PeopleRepository.cs:112-248), which drops the seeded link: "
               f"{ALONE} drops the same links on both messy fixtures"),
    Rule("messy-people", ("refresh",), "Peoples", "removed", "jellyfin-alone", where=(("Id", MESSY_PEOPLE),),
         cause="the same seeded person, once no item names it (messy-people-links), is deleted with its last link "
               f"(Jellyfin.Server.Implementations/Item/PeopleRepository.cs:248, 263-275): {ALONE} deletes the same "
               "rows on both messy fixtures"),
    *(Rule(f"box-set-links-{change}", ("refresh",), "LinkedChildren", change, "jellyfin-alone",
           columns=("ChildId",) if change == "changed" else (),
           where=(("ParentId", SEEDED_BOX_SET), ("ChildType", "0")),
           cause="a full refresh saves a box set again, and its members are written anew, numbered from 0 in their "
                 "order (Jellyfin.Server.Implementations/Item/ItemPersistenceService.cs:560-647), which closes the "
                 "gaps the fixtures' legacy entries left in their seeded box set (SEEDED_BOX_SET): "
                 f"{ALONE} renumbers the same box set's members the same way on each fixture but the fresh install")
      for change in CHANGES),
    Rule("blurhash", ("capture", "scan", "refresh"), "BaseItemImageInfos", "changed", "allowlisted", columns=("Blurhash",),
         where=(("Blurhash", r"b'.+'"),), becomes=r"b'.+'",   # a hash on both sides: none filled in or lost
         cause="a Jellyfin save that measures an image again "
               "(Emby.Server.Implementations/Library/LibraryManager.cs:2556-2562, 2802) stores its own BlurHash of the "
               "same file, which differs from Ferrofin's: recorded in "
               "docs/investigations/jellyfin-writer-parity-relations.md (the Blurhash row) and "
               "docs/investigations/jellyfin-parity-album-covers.md (\"The playlist collage\"), its cause not "
               "isolated, under the owner's decision of 2026-10-31 that matching Jellyfin's hash strings is not a "
               "goal (gl-1058)"),
    Rule("trickplay-bandwidth", WINDOWS, "TrickplayInfos", "changed", "allowlisted", columns=("Bandwidth",), within=0.05,
         cause="the owner accepted a trickplay Bandwidth within 5% of Ferrofin's: the tiles come from another JPEG "
               "encoder (gl-1596)"),
    Rule("migration-history", ("start",), "__EFMigrationsHistory", "added", "checked",
         cause="Jellyfin records each code migration it runs (Jellyfin.Server/Migrations/JellyfinMigrationService.cs:"
               "526-528), as EF does each schema migration; 'it ran the code migrations it runs on the source, and no "
               "schema migration' checks them one by one"),
)


def schema_columns(path):
    """{table: {column: declared type}} of the schema SQL at `path` (Jellyfin's pinned schema)."""
    with open(path, encoding="utf-8") as handle:
        sql = handle.read()
    with closing(sqlite3.connect(":memory:")) as db:
        db.executescript(sql)
        tables = [name for (name,) in db.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")]
        return {table: {row[1]: (row[2] or "").upper() for row in db.execute(f'PRAGMA table_info("{table}")')}
                for table in tables}


def problems(rules, schema):
    """A line per entry of `rules` that does not hold against `schema` (schema_columns)."""
    out = []
    for number, rule in enumerate(rules, 1):
        name = f"entry {number} ({rule.name or '?'}: {rule.table} {rule.change})"
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", rule.name):
            out.append(f"{name}: a name is lower-case letters, digits and dashes")
        columns = schema.get(rule.table)
        if columns is None:
            out.append(f"{name}: no table {rule.table} in Jellyfin's schema")
            continue
        if not rule.windows or set(rule.windows) - set(WINDOWS):
            out.append(f"{name}: windows {list(rule.windows)} not among {', '.join(WINDOWS)}")
        if rule.change not in CHANGES:
            out.append(f"{name}: change {rule.change!r} not among {', '.join(CHANGES)}")
        if rule.kind not in KINDS:
            out.append(f"{name}: kind {rule.kind!r} not among {', '.join(KINDS)}")
        if not rule.cause.strip():
            out.append(f"{name}: no cause")
        elif rule.kind == "allowlisted" and not re.search(r"\bgl-\d+\b", rule.cause):
            out.append(f"{name}: an allowlisted entry's cause names the issue that decided it (gl-<iid>)")
        elif rule.kind == "jellyfin-alone" and not re.search(r"\bJellyfin \d+(\.\d+)* alone\b", rule.cause):
            out.append(f"{name}: a jellyfin-alone entry's cause names the run of Jellyfin <version> alone that shows it")
        if (rule.change == "changed") != bool(rule.columns):
            out.append(f"{name}: a changed row needs the columns it may change, and only a changed row has them")
        for column in (*rule.columns, *(column for column, _ in rule.where)):
            virtual = column == ITEM_TYPE and column not in rule.columns and "ItemId" in columns
            if column not in columns and not virtual:
                out.append(f"{name}: no column {column} in {rule.table}")
        for label, pattern in (*((f"where {c}", p) for c, p in rule.where),
                               *((("becomes", rule.becomes),) if rule.becomes is not None else ())):
            try:
                re.compile(pattern)
            except re.error as error:
                out.append(f"{name}: {label}: {error}")
        if rule.becomes is not None and rule.change != "changed":
            out.append(f"{name}: becomes only on a changed row")
        if rule.keys and (rule.within is not None or any(columns.get(c) != "TEXT" for c in rule.columns)):
            out.append(f"{name}: JSON keys only on text columns, and not with a tolerance")
        if rule.within is not None:
            if not 0 < rule.within < 1:
                out.append(f"{name}: a tolerance is a fraction between 0 and 1, not {rule.within}")
            textual = [c for c in rule.columns if c in columns and columns[c] not in ("INTEGER", "REAL")]
            if textual:
                out.append(f"{name}: a tolerance on a column that is not a number: {', '.join(textual)}")
    if len(set(rules)) != len(rules):
        out.append("an entry is listed twice")
    if len({rule.name for rule in rules}) != len(rules):
        out.append("two entries share a name")
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("mode", choices=("check",))
    parser.add_argument("--schema", required=True, help="Jellyfin's pinned schema SQL")
    args = parser.parse_args(argv)
    try:
        found = problems(RULES, schema_columns(args.schema))
    except (OSError, sqlite3.Error) as error:
        found = [f"cannot read Jellyfin's schema {args.schema}: {error}"]
    for problem in found:
        print(f"allowlist: {problem}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
