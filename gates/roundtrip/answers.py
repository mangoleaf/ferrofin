#!/usr/bin/env python3
"""The answers a round trip compares: what a server says about one copy, one line per answer.

usage.py writes them from Ferrofin before the stop (the stage's oracle), and run.sh writes them again
from Jellyfin after the return; through adoption_normalise (gates/adoption/lib.sh) the two files must
be equal. One capture serves both sides, so a probe added here is compared at once.

    answers.py --base-url URL --data-dir DIR --out FILE

The lines (README.md, "The usage-stage contract"):
    <status>  <metric>  <path>                                    gates/adoption/smoke.sh's probes, as it prints them
    userdata <user> <item> played=<0|1> fav=<0|1> resume=<ticks>  every item the IsPlayed, IsFavorite and
                                                                   IsResumable filters return, for every user, sorted
                                                                   (a playlist only through IsFavorite:
                                                                   DERIVED_FILTERS)
    userplays <user> <item> count=<n> likes=<true|false|->        every item the IsPlayed and Likes filters return,
                                                                   for every user, sorted
    user <name> admin=<0|1> disabled=… folders=… sessions=…       every account's policy and settings, by name
    rated <user> <Season|Episode> <series>/<name>,…               what each account limited by parental rating
                                                                   lists of them (RATED_KINDS), "-" for none
    badlogin <user> <status>                                      each account in GATE_USERS with a password, logging
                                                                   in with a wrong one (before its right one, so that
                                                                   resets the failed-attempt count)
    login <user> <status> token=<yes|no>                          each account the usage stage creates (GATE_USERS),
                                                                   logging in with its password
    device <id> name=<custom name>                                the device each of those logins is
    prefs <user> <sort by> <sort order> <custom prefs>            every account's home-screen display preferences
    apikeys <app names>                                           the API keys, by app name
    libraries <names>                                             the libraries (/Library/MediaFolders), by name
    virtualfolder <name> type=<type> locations=<paths> <option>=<value> …
                                                                  each library as /Library/VirtualFolders reads it
                                                                   from the libraries' folders, shortcut files and
                                                                   options, sorted ("-": no location; "<data>" for
                                                                   the server's ProgramDataPath, /System/Info), with
                                                                   the LIBRARY_OPTIONS
    stream <movie> <status> bytes=<n> sha256=<hex>                the first movie by sort name played directly
                                                                   (/Videos/<id>/stream?static=true): the first
                                                                   STREAM_BYTES of its file, how many and their hash
    collection <Playlist|BoxSet> <items> <name>                   the smoke user's playlists and collections, and
                                                                   how many items each holds
    members <Playlist|BoxSet> <name> = <item names>               their items: a playlist's in its order, a
                                                                   collection's by name
    image <Playlist|BoxSet> <name> <image types>                  which images they have
    shares <owner> <playlist> = <user>:<can edit 0|1>,…           SHARE_OWNER's playlists, each with the accounts
                                                                   it is shared with ("-": none, "error=<status>":
                                                                   refused), as the owner asks; "shares <owner> no
                                                                   session" when the copy has no web session of the
                                                                   owner's
    entries <owner> <playlist> = <item names>                     those playlists' items in their order, as the
                                                                   owner asks, "-" for none
    item <name> lock=<0|1> fields=<locked fields> overview=<n> custom=<rating>
                                                                   the smoke user's movies, by name ("-": no custom
                                                                   rating)
    video <name> sources=<n> parts=<n>                            each of them: its media sources (its versions) and
                                                                   its additional parts
    videos <names>                                                the videos the smoke user lists that are no movie
                                                                   or episode, "-" for none
    subviews <view> = <name>/<type>/<id>=<total>,…                each movies or TV view the smoke user lists with
                                                                   presetViews: the sub-views its browse without
                                                                   Recursive lists, in that order, and how many items
                                                                   each lists
    config <document> <setting>=<value> …                         server settings a dashboard shows, per document
    castreceivers <id>=<name>,…                                   the system settings' cast receivers (Playback's
                                                                   Chromecast list), in their order, "-" for none
The smoke probes run as ADOPTION_USER when it is set (run.sh sets the fixture's oracle user), as smoke.sh
does. Exit status 0 when the file was written; 1 with one line on stdout when the server could not be
asked (an answer the server refused is a line, never a failure: the comparison judges it).
"""

import argparse
import hashlib
import http.client
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
import uuid

import api

HERE = Path(__file__).resolve().parent
ADOPTION = HERE.parent / "adoption"
#: The accounts the usage stage creates, with their passwords: synthetic test accounts, never a real
#: credential. Jellyfin must let each log in with the password Ferrofin stored ("": none).
GATE_USERS = {"roundtrip-user": "roundtrip-password-1", "roundtrip-passwordless": ""}
#: What a login sends besides the password: not "Jellyfin Web", so smoke.sh never picks the session it makes.
DEVICE_ID = "roundtrip-{name}"
LOGIN_AUTH = f'MediaBrowser Client="roundtrip", Device="roundtrip", DeviceId="{DEVICE_ID}", Version="1"'
#: The account whose playlist the fixtures share (gates/adoption/synthetic_fixture.py seed: Synthetic mixed order,
#: shared with synthetic-child), probed through its own web session in the copy.
SHARE_OWNER = "synthetic-adult"
USER_DATA_FILTERS = ("IsPlayed", "IsFavorite", "IsResumable")
#: What rated_lines lists for an account limited by parental rating: the children of a series that carry no rating
#: of their own (gates/adoption/synthetic_media.py RATED_SERIES).
RATED_KINDS = ("Season", "Episode")
# Not Dislikes: it is "not liked", a mixed listing of nearly everything, where upstream shows other users'
# private playlists and Ferrofin does not (an accepted divergence).
USER_PLAYS_FILTERS = ("IsPlayed", "Likes")
#: The filters whose answer for a playlist derives from its items, which have lines of their own: an empty playlist
#: is played, and upstream then lists another user's private one too (the accepted divergence above), so a playlist
#: they return has no line.
DERIVED_FILTERS = ("IsPlayed", "IsResumable")
#: Scalar settings a dashboard shows, per configuration document (/System/Configuration/<key>).
CONFIGURATION = {
    "system": ("UICulture", "PreferredMetadataLanguage", "MetadataCountryCode", "MinResumePct", "MaxResumePct",
               "MinResumeDurationSeconds", "LibraryMonitorDelay", "EnableFolderView",
               "EnableGroupingMoviesIntoCollections", "EnableGroupingShowsIntoCollections",
               "DisplaySpecialsWithinSeasons", "QuickConnectAvailable", "ActivityLogRetentionDays"),
    "encoding": ("EncodingThreadCount", "HardwareAccelerationType", "EnableThrottling", "ThrottleDelaySeconds",
                 "H264Crf", "H265Crf", "EnableTonemapping", "DownMixAudioBoost"),
    "network": ("EnableRemoteAccess", "InternalHttpPort", "EnableHttps", "BaseUrl", "EnableIPv6", "AutoDiscovery"),
    "branding": ("LoginDisclaimer", "CustomCss", "SplashscreenEnabled"),
    "metadata": ("UseFileCreationTimeForDateAdded",),
    "xbmcmetadata": ("ReleaseDateFormat", "SaveImagePathsInNfo", "EnablePathSubstitution", "EnableExtraThumbsDuplication"),
}
#: Library options a library's settings page shows, compared per library (/Library/VirtualFolders LibraryOptions).
LIBRARY_OPTIONS = ("EnableRealtimeMonitor", "EnablePhotos", "EnableInternetProviders", "SaveLocalMetadata",
                   "EnableChapterImageExtraction", "ExtractChapterImagesDuringLibraryScan",
                   "EnableTrickplayImageExtraction", "AutomaticRefreshIntervalDays", "PreferredMetadataLanguage",
                   "MetadataCountryCode")
#: How much of a movie's file the direct-play probe reads: enough to tell the file, not all of a long one.
STREAM_BYTES = 65536


def smoke_credentials(data_dir, account=None):
    """(name, token, device id, id) of the account smoke.sh probes as: ADOPTION_USER, else its default choice
    (adoption_smoke_credentials in gates/adoption/lib.sh, asked rather than copied); or of `account`, from its
    own web session in the copy."""
    result = subprocess.run(
        ["bash", "-c", '. "$1"; adoption_smoke_credentials "$2" "$3"', "-", str(ADOPTION / "lib.sh"),
         str(api.database(data_dir)), account or os.environ.get("ADOPTION_USER", "")],
        capture_output=True, text=True, check=False)
    fields = result.stdout.split()
    if result.returncode != 0 or len(fields) != 4:
        raise api.CheckError(f"no account to probe as: {result.stderr.strip() or 'no answer'}")
    return tuple(fields)


def smoke_user(data_dir):
    """(name, id) of the account smoke.sh probes as."""
    name, _, _, key = smoke_credentials(data_dir)
    return name, key


def smoke_auth(data_dir, account=None):
    """The Authorization header of that account's (or `account`'s) own web session, as smoke.sh sends it."""
    _, token, device, _ = smoke_credentials(data_dir, account)
    # Version: the client version smoke.sh sends for a web session (gates/adoption/smoke.sh USERH)
    return f'MediaBrowser Token="{token}", Client="Jellyfin Web", Device="Chrome", DeviceId="{device}", Version="10.11.8"'


def smoke_lines(base_url, data_dir):
    result = subprocess.run([str(ADOPTION / "smoke.sh"), base_url, str(data_dir)], capture_output=True,
                            text=True, check=False)
    if result.returncode != 0:
        raise api.CheckError(f"smoke.sh failed: {result.stderr.strip() or result.returncode}")
    return result.stdout.splitlines()


def items(server, query, auth=None):
    """(status, the Items of one /Items-shaped answer), as the API key or as `auth`."""
    status, body = server.send("GET", query, auth=auth)
    return status, (body.get("Items") or []) if isinstance(body, dict) else []


def flag(value):
    return int(bool(value))


def accounts(server):
    """(status, every account sorted by name)."""
    status, users = server.send("GET", "/Users")
    return status, sorted(users, key=lambda u: u.get("Name", "")) if status == 200 and isinstance(users, list) else []


def user_items(server, kind, filters):
    """Each account's {item id: UserData} that the filters return, in name order; a line per refused request."""
    status, users = accounts(server)
    if status != 200:
        return [], [f"{kind} /Users {status}"]
    out, refused = [], []
    for user in users:
        seen = {}
        for name in filters:
            query = urllib.parse.urlencode({"userId": user.get("Id"), "Recursive": "true", "Filters": name})
            status, found = items(server, "/Items?" + query)
            if status != 200:
                refused.append(f"{kind} {user.get('Name')} {name} {status}")
            for item in found:
                if name not in DERIVED_FILTERS or item.get("Type") != "Playlist":
                    seen[item.get("Id")] = item.get("UserData") or {}
        out.append((user.get("Name"), sorted(seen.items())))
    return out, refused


def user_data_lines(server):
    found, out = user_items(server, "userdata", USER_DATA_FILTERS)
    for name, seen in found:
        out += [f"userdata {name} {key} played={flag(data.get('Played'))} fav={flag(data.get('IsFavorite'))} "
                f"resume={data.get('PlaybackPositionTicks') or 0}" for key, data in seen]
    return out


def user_plays_lines(server):
    found, out = user_items(server, "userplays", USER_PLAYS_FILTERS)
    for name, seen in found:
        out += [f"userplays {name} {key} count={data.get('PlayCount') or 0} "
                f"likes={'-' if data.get('Likes') is None else str(data['Likes']).lower()}" for key, data in seen]
    return out


def account_lines(server):
    status, users = accounts(server)
    if status != 200:
        return [f"user /Users {status}"]
    out = []
    for user in users:
        policy, config = user.get("Policy") or {}, user.get("Configuration") or {}
        folders = "all" if policy.get("EnableAllFolders") else len(policy.get("EnabledFolders") or [])
        out.append(f"user {user.get('Name')} admin={flag(policy.get('IsAdministrator'))} "
                   f"disabled={flag(policy.get('IsDisabled'))} hidden={flag(policy.get('IsHidden'))} folders={folders} "
                   f"rating={policy.get('MaxParentalRating')} download={flag(policy.get('EnableContentDownloading'))} "
                   f"sessions={policy.get('MaxActiveSessions')} audio={config.get('AudioLanguagePreference')} "
                   f"subs={config.get('SubtitleMode')} autoplay={flag(config.get('EnableNextEpisodeAutoPlay'))}")
    return out


def login_lines(server):
    status, users = accounts(server)
    present = {u.get("Name") for u in users}
    out = []
    for name, password in sorted(GATE_USERS.items()):
        if name not in present:
            continue
        auth = LOGIN_AUTH.format(name=name)
        # Jellyfin 12 reports every account as having a password, so a wrong one refused is what shows one is kept.
        if password:
            status, _ = server.send("POST", "/Users/AuthenticateByName", {"Username": name, "Pw": "wrong-" + password},
                                    auth=auth)
            out.append(f"badlogin {name} {status}")
        status, body = server.send("POST", "/Users/AuthenticateByName", {"Username": name, "Pw": password}, auth=auth)
        token = "yes" if isinstance(body, dict) and body.get("AccessToken") else "no"
        out.append(f"login {name} {status} token={token}")
        device = DEVICE_ID.format(name=name)
        status, info = server.send("GET", "/Devices/Info?" + urllib.parse.urlencode({"id": device}))
        custom = info.get("CustomName") if status == 200 and isinstance(info, dict) else f"error={status}"
        out.append(f"device {device} name={custom}")
    return out


def preference_lines(server):
    status, users = accounts(server)
    if status != 200:
        return [f"prefs /Users {status}"]
    out = []
    for user in users:
        query = urllib.parse.urlencode({"userId": user.get("Id"), "client": "emby"})
        status, prefs = server.send("GET", "/DisplayPreferences/usersettings?" + query)
        if status != 200 or not isinstance(prefs, dict):
            out.append(f"prefs {user.get('Name')} {status}")
            continue
        custom = ",".join(f"{key}={value}" for key, value in sorted((prefs.get("CustomPrefs") or {}).items()))
        out.append(f"prefs {user.get('Name')} {prefs.get('SortBy')} {prefs.get('SortOrder')} {custom}")
    return out


def server_lines(server):
    """API keys, libraries and settings."""
    status, keys = server.send("GET", "/Auth/Keys")
    names = sorted(row.get("AppName") or "" for row in (keys or {}).get("Items") or []) if status == 200 else []
    out = [f"apikeys {','.join(names) if status == 200 else f'error={status}'}"]
    status, found = items(server, "/Library/MediaFolders")
    out.append(f"libraries {','.join(sorted(row.get('Name') or '' for row in found)) if status == 200 else f'error={status}'}")
    status, folders = server.send("GET", "/Library/VirtualFolders")
    if status != 200 or not isinstance(folders, list):
        out.append(f"virtualfolder error={status}")
    else:
        _, info = server.send("GET", "/System/Info")
        home = info.get("ProgramDataPath") if isinstance(info, dict) else None
        out += sorted(f"virtualfolder {row.get('Name')} type={row.get('CollectionType')} "
                      f"locations={','.join(sorted(located(p, home) for p in row.get('Locations') or [])) or '-'} "
                      + " ".join(f"{field}={number((row.get('LibraryOptions') or {}).get(field))}"
                                 for field in LIBRARY_OPTIONS) for row in folders)
    for key, fields in CONFIGURATION.items():
        status, document = server.send("GET", "/System/Configuration" + ("" if key == "system" else f"/{key}"))
        if status != 200 or not isinstance(document, dict):
            out.append(f"config {key} error={status}")
            continue
        out.append(f"config {key} " + " ".join(f"{field}={number(document.get(field))}" for field in fields))
        if key == "system":
            # in order: the first is the receiver of every account that picked none
            # (Jellyfin.Server.Implementations/Users/UserManager.cs:481-484)
            receivers = document.get("CastReceiverApplications") or []
            out.append("castreceivers " + (",".join(f"{r.get('Id')}={r.get('Name')}" for r in receivers) or "-"))
    return out


def located(path, home):
    """A library location in the server's own directory (a collections library's) named from it, as <data>/…: Ferrofin
    and Jellyfin run the copy at different paths."""
    home = (home or "").rstrip("/")
    return "<data>" + path[len(home):] if home and path.startswith(home + "/") else path


def number(value):
    """A setting's value; a whole float as an integer, since Ferrofin writes 2.0 where Jellyfin writes 2."""
    return int(value) if isinstance(value, float) and value.is_integer() else value


def image_types(server, item):
    """The types of one item's images. Not their sizes, which Jellyfin measures again on its own saves."""
    status, images = server.send("GET", f"/Items/{item}/Images")
    if status != 200 or not isinstance(images, list):
        return f"error={status}"
    return ",".join(sorted({row.get("ImageType") or "" for row in images})) or "-"


def movie_lines(server, user_id):
    """The `item` and `video` line of each of the account's movies, then its `videos` line."""
    by_user = urllib.parse.urlencode({"userId": user_id})
    query = urllib.parse.urlencode({"userId": user_id, "Recursive": "true", "IncludeItemTypes": "Movie",
                                    "SortBy": "SortName", "SortOrder": "Ascending"})
    status, found = items(server, "/Items?" + query)
    if status != 200:
        return [f"item /Items {status}"]
    out = []
    for movie in sorted(found, key=lambda m: (m.get("Name") or "", m.get("Id") or "")):
        status, item = server.send("GET", f"/Items/{movie.get('Id')}?{by_user}")
        if status != 200 or not isinstance(item, dict):
            out.append(f"item {movie.get('Name')} error={status}")
            continue
        out.append(f"item {item.get('Name')} lock={flag(item.get('LockData'))} "
                   f"fields={','.join(sorted(item.get('LockedFields') or [])) or '-'} overview={len(item.get('Overview') or '')} "
                   f"custom={item.get('CustomRating') or '-'}")
        status, parts = server.send("GET", f"/Videos/{movie.get('Id')}/AdditionalParts?{by_user}")
        parts = parts.get("TotalRecordCount") if status == 200 and isinstance(parts, dict) else f"error={status}"
        out.append(f"video {item.get('Name')} sources={len(item.get('MediaSources') or [])} parts={parts}")
    # A version or an additional part lists as a video of its own once it lost its owner or its primary.
    status, loose = items(server, "/Items?" + urllib.parse.urlencode(
        {"userId": user_id, "Recursive": "true", "IncludeItemTypes": "Video"}))
    names = ",".join(sorted(row.get("Name") or "" for row in loose)) or "-" if status == 200 else f"error={status}"
    out.append(f"videos {names}")
    return out


def subview_lines(server, user_id):
    """The `subviews` line of each movies and TV view the account's /UserViews lists with presetViews (its shadow
    views): the sub-views a browse of it without Recursive lists, which the server writes as it lists them, in
    their order, and each one's TotalRecordCount."""
    by_user = [("userId", user_id)]
    query = urllib.parse.urlencode([*by_user, ("presetViews", "movies"), ("presetViews", "tvshows")])
    status, views = items(server, "/UserViews?" + query)
    if status != 200:
        return [f"subviews /UserViews {status}"]
    out = []
    for view in sorted(views, key=lambda v: (v.get("Name") or "", v.get("Id") or "")):
        if view.get("Type") != "UserView" or view.get("CollectionType") not in ("movies", "tvshows"):
            continue
        status, subs = items(server, "/Items?" + urllib.parse.urlencode([*by_user, ("ParentId", view.get("Id"))]))
        if status != 200:
            out.append(f"subviews {view.get('Name')} error={status}")
            continue
        listed = []
        for sub in subs:
            status, body = server.send("GET", "/Items?" + urllib.parse.urlencode([*by_user, ("ParentId", sub.get("Id"))]))
            total = body.get("TotalRecordCount") if status == 200 and isinstance(body, dict) else f"error={status}"
            listed.append(f"{sub.get('Name')}/{sub.get('CollectionType')}/{uuid_hex(sub.get('Id'))}={total}")
        out.append(f"subviews {view.get('Name')} = {','.join(listed) or '-'}")
    return out


def rated_lines(server):
    """What each account limited by parental rating lists of seasons and episodes, by series and name. /Items
    filters on the scores stored on each row and checks no item against its parents, so a season or an
    episode that lost the score it inherits from a series rated above the limit shows here."""
    status, users = accounts(server)
    if status != 200:
        return [f"rated /Users {status}"]
    out = []
    for user in users:
        if (user.get("Policy") or {}).get("MaxParentalRating") is None:
            continue
        for kind in RATED_KINDS:
            query = urllib.parse.urlencode({"userId": user.get("Id"), "Recursive": "true", "IncludeItemTypes": kind})
            status, found = items(server, "/Items?" + query)
            names = (",".join(sorted(f"{row.get('SeriesName')}/{row.get('Name')}" for row in found)) or "-"
                     if status == 200 else f"error={status}")
            out.append(f"rated {user.get('Name')} {kind} {names}")
    return out


def stream_lines(server, user_id):
    """The first movie by sort name, as smoke.sh picks it, played directly: the status, and how many of the first
    STREAM_BYTES of its file came and their hash."""
    query = urllib.parse.urlencode({"userId": user_id, "Recursive": "true", "IncludeItemTypes": "Movie",
                                    "SortBy": "SortName", "SortOrder": "Ascending", "Limit": "1"})
    status, found = items(server, "/Items?" + query)
    if status != 200 or not found:
        return [f"stream /Items {status} movies={len(found)}"]
    request = urllib.request.Request(f"{server.base}/Videos/{found[0].get('Id')}/stream?static=true",
                                     headers={"Authorization": server.auth})
    try:
        with urllib.request.urlopen(request, timeout=api.REQUEST_SECONDS) as response:
            status, body = response.status, response.read(STREAM_BYTES)
    except urllib.error.HTTPError as error:
        status, body = error.code, b""
        error.close()
    except (OSError, http.client.HTTPException) as error:
        raise api.CheckError(f"GET /Videos/<id>/stream: no answer ({type(error).__name__})") from None
    # 16 hex digits of the hash: enough to tell two files apart on one line
    return [f"stream {found[0].get('Name')} {status} bytes={len(body)} sha256={hashlib.sha256(body).hexdigest()[:16]}"]


def collection_lines(server, user_id):
    query = urllib.parse.urlencode({"userId": user_id, "Recursive": "true", "IncludeItemTypes": "Playlist,BoxSet",
                                    "SortBy": "SortName", "SortOrder": "Ascending"})
    status, found = items(server, "/Items?" + query)
    if status != 200:
        return [f"collection /Items {status}"]
    out = []
    for item in found:
        if item.get("Type") == "Playlist":
            path = f"/Playlists/{item.get('Id')}/Items?" + urllib.parse.urlencode({"userId": user_id})
        else:
            path = "/Items?" + urllib.parse.urlencode({"userId": user_id, "ParentId": item.get("Id")})
        status, body = server.send("GET", path)
        ok = status == 200 and isinstance(body, dict)
        count = body.get("TotalRecordCount") if ok else f"error={status}"
        out.append(f"collection {item.get('Type')} {count} {item.get('Name')}")
        names = [row.get("Name") or "" for row in body.get("Items") or []] if ok else [f"error={status}"]
        if item.get("Type") != "Playlist":
            names.sort()
        out.append(f"members {item.get('Type')} {item.get('Name')} = {','.join(names)}")
        out.append(f"image {item.get('Type')} {item.get('Name')} {image_types(server, item.get('Id'))}")
    return out


def share_lines(server, data_dir):
    """SHARE_OWNER's playlists, each with the accounts it is shared with, as the owner asks (upstream answers the
    owner only); one line when the copy has no web session of the owner's."""
    try:
        _, _, _, owner = smoke_credentials(data_dir, SHARE_OWNER)
    except api.CheckError:
        return [f"shares {SHARE_OWNER} no session"]
    auth = smoke_auth(data_dir, SHARE_OWNER)
    query = urllib.parse.urlencode({"userId": owner, "Recursive": "true", "IncludeItemTypes": "Playlist"})
    status, found = items(server, "/Items?" + query, auth)
    if status != 200:
        return [f"shares {SHARE_OWNER} /Items {status}"]
    _, users = accounts(server)
    names = {uuid_hex(user.get("Id")): user.get("Name") for user in users}
    out = []
    for playlist in found:
        status, shares = server.send("GET", f"/Playlists/{playlist.get('Id')}/Users", auth=auth)
        if status != 200 or not isinstance(shares, list):
            listed = f"error={status}"   # a playlist the owner sees but does not own: upstream answers 403
        else:
            listed = ",".join(sorted(f"{names.get(uuid_hex(share.get('UserId')), share.get('UserId'))}:"
                                     f"{flag(share.get('CanEdit'))}" for share in shares)) or "-"
        out.append(f"shares {SHARE_OWNER} {playlist.get('Name')} = {listed}")
        status, body = items(server, f"/Playlists/{playlist.get('Id')}/Items?" + urllib.parse.urlencode(
            {"userId": owner}), auth)
        entries = ",".join(row.get("Name") or "" for row in body) or "-" if status == 200 else f"error={status}"
        out.append(f"entries {SHARE_OWNER} {playlist.get('Name')} = {entries}")
    return sorted(out)


def uuid_hex(value):
    """A user id as 32 hex digits, however a server spells it; a value that is no id as it is."""
    try:
        return uuid.UUID(str(value)).hex
    except ValueError:
        return value


def capture(base_url, data_dir):
    """Every answer, in file order."""
    server = api.Server(base_url, data_dir)
    _, user_id = smoke_user(data_dir)
    return (smoke_lines(base_url, data_dir) + user_data_lines(server) + user_plays_lines(server)
            + account_lines(server) + rated_lines(server) + login_lines(server) + preference_lines(server)
            + server_lines(server) + collection_lines(server, user_id) + share_lines(server, data_dir)
            + movie_lines(server, user_id) + stream_lines(server, user_id) + subview_lines(server, user_id))


def write(path, lines):
    partial = Path(f"{path}.partial")
    partial.write_text("".join(f"{line}\n" for line in lines), encoding="utf-8")
    partial.replace(path)   # a file that exists is a whole one


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--data-dir", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    try:
        write(args.out, capture(args.base_url, args.data_dir))
    except api.CheckError as error:
        print(error)
        return 1
    except (OSError, ValueError, KeyError, TypeError, AttributeError, sqlite3.Error) as error:
        print(f"cannot read the copy or write {args.out}: {type(error).__name__}: {error}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
