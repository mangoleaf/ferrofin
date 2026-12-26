#!/usr/bin/env python3
"""Generate crates/ferrofin-api/src/query/{non_nullable,required,body}.json.

For every upstream API action, list the query parameters whose C# type is a
NON-nullable value type (`bool enableTotalRecordCount = true`, `int limit =
20`, `Guid itemId`, an enum), `[Required]` or not. ASP.NET's
`SimpleTypeModelBinder` binds an empty or whitespace value to null and
`CheckModel` then rejects it for exactly these parameters ("The value '' is
invalid.", 400); a nullable parameter (`bool? isFavorite`) or a reference type
(`string`) just binds null. The OpenAPI document cannot tell the two apart
(`bool? enableImages = true` also carries `default: true`), so the C# action
signatures are the source.

`required.json` lists the parameters `[Required]` refuses when absent or bound
to null: `[Required]`, or a non-nullable `string` without a default (MVC's
implicit `[Required]` under nullable reference types). Absent, or a blank
value of a type not in the first table (`[Required] string searchTerm`),
validation answers "The X field is required." (400); an absent non-nullable
value type binds its default.

`body.json` names each action's `[FromBody]` parameter. When its body fails to
bind, ASP.NET files a second entry beside the complaint, keyed by the C#
parameter name: "The X field is required." for a required parameter
(`[Required]`, or a non-nullable type, MVC's implicit `[Required]`), "A value
for the 'X' parameter or property was not provided." for `[BindRequired]`
(measured on Jellyfin 12.4). The value is `[name, message]`, or `[]` when
ASP.NET files no entry: a nullable (`X?`) parameter, a non-nullable-looking one
in a project without `<Nullable>enable</Nullable>` (not implicitly required),
or any on a controller without `[ApiController]`, whose invalid model reaches
the action instead of a 400.

The tables also cover the plugins Ferrofin ports, read from each plugin's
checkout beside the Jellyfin one at the revisions ported (the
`crates/ferrofin-extensions/build.rs` pins, after any older revision whose
removed routes Ferrofin still serves; OpenSubtitles is plugin v25), with the
plugin's own enums and nullable context. A controller without
`[ApiController]` has no query rows either: its invalid model reaches the
action.

Routes come from each action's own attributes — the controller's `[Route]`
plus every `[HttpGet|Head|Post|Put|Delete|Patch("…")]`, aliases (`Name = …`)
included — so obsolete actions the OpenAPI document omits (`/Users/{userId}/
Items`) are covered too. Each release's controllers are read with `git show`,
so the output is reproducible; the newer release wins:

    contracts/gen_query_nullability.py /path/to/jellyfin

Keys are `METHOD /Path/{param}` as upstream writes them; the server compares
them with parameters erased and literals case-folded.
"""
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "crates/ferrofin-api/src/query/non_nullable.json"
OUT_REQUIRED = ROOT / "crates/ferrofin-api/src/query/required.json"
OUT_BODY = ROOT / "crates/ferrofin-api/src/query/body.json"
TAGS = ["v10.11.8", "v12.1", "v12.4"]  # later wins
BUILD_RS = (ROOT / "crates/ferrofin-extensions/build.rs").read_text()


def pin(name):
    return re.search(rf'{name}_REV: &str = "(\w+)"', BUILD_RS).group(1)


# (checkout beside the Jellyfin one, revisions (later wins), controllers,
# project file). Intro Skipper's `db09359` (the port before 12.0) adds the
# routes 12.0 removed that Ferrofin still serves (`POST /Episode/{Id}/Timestamps`,
# `POST /Intros/DisabledEpisodes/Update`).
PLUGINS = [
    ("intro-skipper", ["db09359a520dc91cf51336e508634513d1800fa8", pin("INTRO_SKIPPER")],
     "IntroSkipper/Controllers", "IntroSkipper/IntroSkipper.csproj"),
    ("jellyfin-plugin-file-transformation", [pin("FILE_TRANSFORMATION")],
     "src/Jellyfin.Plugin.FileTransformation/Controller",
     "src/Jellyfin.Plugin.FileTransformation/Jellyfin.Plugin.FileTransformation.csproj"),
    ("jellyfin-plugin-ldapauth", [pin("LDAP_AUTH")], "LDAP-Auth/Api", "LDAP-Auth/LDAP-Auth.csproj"),
    ("jellyfin-smartlists-plugin", [pin("SMART_LISTS")],
     "Jellyfin.Plugin.SmartLists/Api/Controllers",
     "Jellyfin.Plugin.SmartLists/Jellyfin.Plugin.SmartLists.csproj"),
    ("jellyfin-plugin-opensubtitles", ["v25"], "Jellyfin.Plugin.OpenSubtitles/API",
     "Jellyfin.Plugin.OpenSubtitles/Jellyfin.Plugin.OpenSubtitles.csproj"),
]
VALUE_TYPES = {
    "bool", "byte", "sbyte", "short", "ushort", "int", "uint", "long", "ulong",
    "float", "double", "decimal", "Guid", "DateTime", "DateTimeOffset", "TimeSpan",
}
HTTP = re.compile(r'\[Http(Get|Head|Post|Put|Delete|Patch)(?:\(\s*(?:"([^"]*)")?[^\]]*\))?\]')


def git(repo, *args):
    return subprocess.run(["git", "-C", repo, *args], check=True,
                          capture_output=True, text=True).stdout


def enum_names(repo, tag):
    """Every C# enum declared at `tag` (they are value types too)."""
    found = subprocess.run(["git", "-C", repo, "grep", "-h", "-o", "-E", r"public enum [A-Za-z0-9_]+",
                            tag, "--", "*.cs"], capture_output=True, text=True)
    if found.returncode > 1:  # 1 is "no enum"
        sys.exit(f"git grep in {repo} at {tag}: {found.stderr}")
    out = found.stdout
    return {line.split()[-1] for line in out.splitlines()}


def split_params(params):
    depth, current, out = 0, "", []
    for ch in params:
        if ch in "<([":
            depth += 1
        elif ch in ">)]":
            depth -= 1
        if ch == "," and depth == 0:
            out.append(current)
            current = ""
        else:
            current += ch
    if current.strip():
        out.append(current)
    return out


def non_nullable(params, enums, nullable=True):
    """(non-nullable value-type names, names `[Required]` refuses null for).
    `nullable`: the project has nullable reference types on."""
    names, present = [], []
    for param in split_params(params):
        param = " ".join(param.split())
        # Only the LEADING `[...]` blocks are attributes; `[]` after a type
        # name is an array.
        lead = re.match(r"\s*((?:\[[^\]]*\]\s*)*)", param).group(1)
        if "FromQuery" not in lead:
            continue
        has_default = "=" in param[len(lead):]
        decl = param[len(lead):].split("=")[0].strip()
        parts = decl.split()
        if len(parts) < 2:
            continue
        ty, name = parts[-2], parts[-1]
        if ty.endswith("[]") or "<" in ty:
            continue
        # `[Required]` refuses null, and so, with nullable reference types on
        # (`<Nullable>enable</Nullable>`), does a non-nullable `string`
        # without a default (MVC's implicit required).
        required = re.search(r"\bRequired\b", lead) is not None
        nonnull_value = not ty.endswith("?") and (ty in VALUE_TYPES or ty in enums)
        nonnull_string = nullable and ty == "string"
        override = re.search(r'FromQuery\s*\(\s*Name\s*=\s*"([^"]+)"', lead)
        member = override.group(1) if override else name
        if nonnull_value:
            names.append(member)
        if required or (nonnull_string and not has_default):
            present.append(member)
    return names, present


def body_parameter(params, nullable, api_controller):
    """`[name, message]` for the `[FromBody]` parameter, `[]` when ASP.NET
    files no entry for it, `None` when the action binds no body."""
    for param in split_params(params):
        param = " ".join(param.split())
        lead = re.match(r"\s*((?:\[[^\]]*\]\s*)*)", param).group(1)
        if "FromBody" not in lead:
            continue
        ty, name = param[len(lead):].split("=")[0].split()[-2:]
        if not api_controller:
            return []
        if re.search(r"\bBindRequired\b", lead):
            return [name, f"A value for the '{name}' parameter or property was not provided."]
        if re.search(r"\bRequired\b", lead) or (nullable and not ty.endswith("?")):
            return [name, f"The {name} field is required."]
        return []
    return None


def join_route(prefix, template):
    if template is None or template == "":
        path = prefix
    elif template.startswith(("~/", "/")):
        path = template.lstrip("~/")
    else:
        path = f"{prefix}/{template}" if prefix else template
    return "/" + path.strip("/")


def actions(repo, tag, enums, controllers="Jellyfin.Api/Controllers", nullable=True):
    """(METHOD, path) -> non-nullable query names, for every controller action."""
    table = {}
    files = git(repo, "ls-tree", "-r", "--name-only", tag, "--", controllers).split()
    for path in files:
        if not path.endswith(".cs"):
            continue
        text = git(repo, "show", f"{tag}:{path}")
        # A controller without its own `[Route]` inherits
        # `BaseJellyfinApiController`'s `[Route("[controller]")]` and
        # `[ApiController]`; a plugin's `ControllerBase` carries neither.
        jellyfin = re.search(r":\s*BaseJellyfinApiController\b", text) is not None
        api_controller = jellyfin or "[ApiController]" in text
        class_match = re.search(r"public\s+(?:sealed\s+|abstract\s+|partial\s+)*class\s+(\w+?)(?:Controller)?\b", text)
        controller = class_match.group(1) if class_match else ""
        prefix_match = re.search(r'\[Route\("([^"]*)"\)\]\s*(?:\[[^\]]*\]\s*)*public\s+(?:sealed\s+|abstract\s+|partial\s+)*class', text)
        prefix = prefix_match.group(1) if prefix_match else "[controller]" if jellyfin else ""
        prefix = prefix.replace("[controller]", controller).strip("/")
        for match in re.finditer(r"public\s+[^\n(;=]*?\s(\w+)\(", text):
            start = match.end()
            depth, i = 1, start
            while depth and i < len(text):
                depth += {"(": 1, ")": -1}.get(text[i], 0)
                i += 1
            if not text[i:i + 40].lstrip().startswith(("{", "=>")):
                continue
            # The attribute lines directly above the declaration.
            lines = text[:match.start()].splitlines()
            attrs = []
            for line in reversed(lines):
                stripped = line.strip()
                if stripped.startswith("[") or stripped.startswith("///") or not stripped:
                    if stripped.startswith("["):
                        attrs.append(stripped)
                    if not stripped and attrs:
                        break
                    continue
                break
            routes = [(m.group(1).upper(), join_route(prefix, m.group(2))) for m in HTTP.finditer(" ".join(attrs))]
            if not routes:
                continue
            params = text[start:i - 1]
            query = non_nullable(params, enums, nullable) if api_controller else ([], [])
            names = (*query, body_parameter(params, nullable, api_controller))
            for route in routes:
                table[route] = names
    return table


def main():
    repo = sys.argv[1] if len(sys.argv) > 1 else str(Path.home() / "dev/3rdparty/jellyfin")
    merged = {}
    for tag in TAGS:
        merged.update(actions(repo, tag, enum_names(repo, tag)))
    table = {f"{m} {p}": sorted(set(n[0]), key=str.lower) for (m, p), n in merged.items() if n[0]}
    required = {f"{m} {p}": sorted(set(n[1]), key=str.lower) for (m, p), n in merged.items() if n[1]}
    body = {f"{m} {p}": n[2] for (m, p), n in merged.items() if n[2] is not None}
    # The server matches routes by shape (parameters erased, literals
    # case-folded); two routes of one shape must agree.
    shapes = {}
    for (m, p), n in merged.items():
        shape = (m, "/".join("{}" if "{" in s else s.lower() for s in p.split("/")))
        if shape in shapes and (sorted(shapes[shape][0]), sorted(shapes[shape][1]), shapes[shape][2]) != (sorted(n[0]), sorted(n[1]), n[2]):
            sys.exit(f"routes collide on shape {shape}: {shapes[shape]} vs {n}")
        shapes[shape] = n
    for name, revs, controllers, project in PLUGINS:
        plugin = str(Path(repo).parent / name)
        routes = {}
        for rev in revs:
            git(plugin, "cat-file", "-e", f"{rev}:{project}")  # a wrong path must not read as "not nullable"
            nullable = subprocess.run(
                ["git", "-C", plugin, "grep", "-q", "<Nullable>enable</Nullable>", rev, "--", project,
                 "Directory.Build.props"]).returncode == 0
            routes.update(actions(plugin, rev, enum_names(plugin, rev), controllers, nullable))
        for (m, p), n in routes.items():
            shape = (m, "/".join("{}" if "{" in s else s.lower() for s in p.split("/")))
            if shape in shapes:
                sys.exit(f"{name} route {m} {p} collides on shape {shape}")
            shapes[shape] = n
            if n[0]:
                table[f"{m} {p}"] = sorted(set(n[0]), key=str.lower)
            if n[1]:
                required[f"{m} {p}"] = sorted(set(n[1]), key=str.lower)
            if n[2] is not None:
                body[f"{m} {p}"] = n[2]
    OUT.write_text(json.dumps(dict(sorted(table.items())), indent=1) + "\n")
    OUT_REQUIRED.write_text(json.dumps(dict(sorted(required.items())), indent=1) + "\n")
    OUT_BODY.write_text(json.dumps(dict(sorted(body.items())), indent=1) + "\n")
    print(f"{len(table)} routes, {sum(map(len, table.values()))} parameters -> {OUT.relative_to(ROOT)}")
    print(f"{len(required)} routes, {sum(map(len, required.values()))} parameters -> {OUT_REQUIRED.relative_to(ROOT)}")
    print(f"{len(body)} routes, {sum(map(bool, body.values()))} required -> {OUT_BODY.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
