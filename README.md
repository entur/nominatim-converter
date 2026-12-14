# nominatim-converter

Turns national geodata - stop places, address registries, place names, points of interest
and OpenStreetMap - into a single [Nominatim](https://nominatim.org/)-compatible NDJSON dump
that [Photon](https://github.com/komoot/photon) can index. It is the data half of Entur's
geocoder: [entur/geocoder](https://github.com/entur/geocoder) runs the search API and the
nightly import pipeline, and this tool produces what that pipeline imports. One Rust binary,
no database, no Nominatim install.

```mermaid
flowchart LR
    A["NeTEx, CSV/GML, PBF, GeoPackage"] --> B[nominatim-converter]
    B --> C[nominatim.ndjson]
    C --> D[Photon index]
    D --> E[Geocoder API]
```

## Data sources

| Source | Input | Description |
|--------|-------|-------------|
| **stopplace** | NeTEx XML | NSR/SAM stop places and groups of stop places, with fare zones |
| **matrikkel** | CSV + GML | Kartverket address registry (vegadresser), with street aggregation |
| **stedsnavn** | GML | Kartverket place names (SSR) |
| **poi** | NeTEx XML | Points of interest |
| **osm** | PBF | OpenStreetMap nodes, ways and relations |
| **belagenhet** | GeoPackage | Lantmäteriet belägenhetsadresser (Swedish addresses) |

## Build

Requires Rust 2024 edition (1.85+); PROJ is statically linked via `bundled_proj`.

```bash
cargo build --release      # -> target/release/nominatim-converter
```

## Usage

Everything is driven by a `converter.json` - which sources to import, where their data comes
from, and how they are ranked. See [`converter.example.json`](converter.example.json) for the
full schema.

```bash
nominatim-converter build -c converter.json -o output.ndjson -f
```

`build` converts every source that has a section in the config and appends them into one
NDJSON, in a fixed order (matrikkel, stedsnavn, poi, stopplace, osm, belagenhet). Each
section's `input` says where the data comes from:

```json
"matrikkel":  { "input": { "region": "all" }, ... },                  // Geonorge download
"stopPlace":  { "input": { "url": "https://.../Current_latest.zip" }, ... },
"osm":        { "input": { "file": "norway-latest.osm.pbf" }, ... },  // local file
"belagenhet": { "input": { "municipality": "all" }, ... }             // Lantmäteriet download
```

`osm` and `stopPlace` also take a list of inputs, converted in order with the same settings
(`minLines` applies to each). An OSM object already written by an earlier input, as happens
where two country extracts overlap, is skipped:

```json
"osm": { "input": [{ "url": ".../norway-latest.osm.pbf" }, { "url": ".../sweden-latest.osm.pbf" }], ... }
```

To skip a source, omit its section entirely; a section without an `input` is a hard error.
`region` and `municipality` trigger downloads (`regions` and `municipalities` list the valid
codes); `municipality` needs Lantmäteriet Geotorget credentials in `LANTMATERIET_USER` /
`LANTMATERIET_PASS`, from the environment or a `.env` file.

### Single-source subcommands

For debugging and ad-hoc runs, one **local** file at a time. These never download.

```bash
nominatim-converter stopplace  -i stop_places.xml -o out.ndjson -c converter.json
nominatim-converter matrikkel  -i adresse.csv -o out.ndjson -c converter.json -g stedsnavn.gml
nominatim-converter stedsnavn  -i stedsnavn.gml -o out.ndjson -c converter.json
nominatim-converter poi        -i poi.xml -o out.ndjson -c converter.json
nominatim-converter osm        -i planet.osm.pbf -o out.ndjson -c converter.json
nominatim-converter belagenhet -i belagenhetsadresser_kn0180.gpkg -o out.ndjson -c converter.json
```

### Flags

| Flag | Description |
|------|-------------|
| `-i` | Input file (single-source subcommands; required) |
| `-o` | Output file (required) |
| `-c` | Config file (defaults to `converter.json` in CWD; required for `build`) |
| `-f` / `-a` | Force overwrite / append to existing output |
| `-d` | Cache directory for downloads; also via `NOMINATIM_CACHE_DIR` |
| `--refresh-cache` | Ignore cache hits and re-download |
| `-u` | Local `id;name;usage` CSV that boosts popular entities |
| `--min-lines <N>` | Abort if fewer than N entries are written |
| `--warn-if-stale[=HOURS]` | Warn when a resolved source is older than HOURS (bare = 24) |

## Features

### Fare zones

Stop place fare zones come from the `:FareZone:` refs in each stop's `<tariffZones>`, with
authorities from the same input's `<FareFrame>`. A multimodal parent also carries its children's
zones.

### Stop place dedupe

A stop registered in two registers (NSR and SSR at the Swedish border) can be listed in a CSV
of `id_a,id_b,preferred_id[,...]` rows after a header. `build` drops the id that is not
preferred, unless the preferred id is missing from every input, so a stale row never removes a
stop altogether; rows kept that way are printed as a warning. A row that contradicts another,
or chains through it, is an error. A child whose parent is dropped becomes a standalone stop,
and a group whose members are all dropped is left out. Dedupe runs in `build` only.

```json
"stopPlace": {
  "input": [{ "url": ".../Current_latest.zip" }, { "url": ".../stops_sweden_latest.zip" }],
  "dedupe": { "input": { "url": "https://raw.githubusercontent.com/entur/geocoder-data/main/dedupe-no-se.csv" } },
  "countryRegisters": { "no": "nsr", "se": "ssr" },
  "countryRegistersKeepModes": ["air"]
}
```

`countryRegisters` maps a country to the register (id codespace) that owns its stops. A stop
another register has inside that country, by coordinates, is dropped when an owner stop is near:
within 200 m, or within 500 m with exactly its name (NSR and SSR put Stockholm C 242 m apart).
This catches SSR's copies of Norwegian stations whatever their ids; a stop with no owner stop
near is kept. The dropped and kept stops are printed. It is an error when no input has an owner
stop, so a misspelled register can't empty a country. Dropped stops count as missing for the
CSV, so a pair never loses both sides. `build` only, like the CSV.

`countryRegistersKeepModes` keeps a stop when it, or one of its children, has a listed NeTEx
mode no near owner stop has. SSR has only a bus stop at most Swedish airports, so `["air"]`
keeps NSR's airport hubs there. A mode no input stop has is an error, and so is the key without
`countryRegisters`.

A dropped NSR stop hands on to its counterpart: the near owner stop with its name, else one
sharing a mode, else any, the nearest first and then the most popular, since SSR often has a bus
and a rail stop at one point. Only NSR stops hand on, as SSR's names for Norwegian stops are
often stale and its interchange weighting must not change Norwegian ranking. A child whose
parent is kept hands nothing on, since the parent already indexes its names.

- Names: its name and alternative names that no near owner stop is indexed with go into the
  counterpart's `alt_name`. A name counts as had when it equals one, or starts one followed by a
  space, ignoring case, punctuation and ä/æ, ö/ø. This keeps NSR's Norwegian names for Swedish
  stops searchable ("Gjellø", "Gøteborg bussterminal") and its "X station" names where SSR has
  "X jvg".
- Ranking: a counterpart with its name or a shared mode takes its interchange factor and usage
  boost where higher, so SSR's Stockholm C, only `interchangeAllowed`, ranks above Stockholm City.
- Groups: a group whose members were all dropped for an owner stop is kept (Stockholm,
  Göteborg, Karlstad). Its locality, extent and importance still come from the NSR members.

A CSV row that drops a counterpart hands what it was given on to the preferred stop.

### Country importance factors

A top-level `countryImportanceFactors` map scales importance by country for stops, groups, OSM
entities and belagenhet addresses, after normalization and the group cap. Keys are alpha-2
codes or `*` for every other country; factors must be in (0, 1]. Entities with no country are
unchanged. Prod keeps foreign hubs like Berlin below Norwegian places, and nordic also ranks
Swedish hits below Norwegian ones:

```json
"countryImportanceFactors": { "*": 0.5, "no": 1.0, "se": 0.6 }
```

Importance is one additive term in Photon's rank, so a factor settles near-ties but does not
override a large importance gap.

### Hub lift

`stopPlace.groupOfStopPlaces.liftHubs: true` lifts the rail and bus stations that are members of a
stop place group (GoSP): each gains 0.2 importance, capped 0.2 below its group. Photon ranks an exact
name match 0.2 above a prefix match, so without it "Bergen stasjon" (0.53) sinks below dozens of
small "Berge" stops (0.08) for `berge`. The lift is applied before the country factor.

```json
"groupOfStopPlaces": { "rankAddress": 30, "liftHubs": true }
```

### Usage boost

A semicolon-separated `id;name;usage` CSV nudges popular entities up the importance ranking.
`build` resolves it from the `usage` section's `input`; the subcommands take a local path via `-u`.

```
id;name;usage
NSR:StopPlace:59872;Oslo S;139608
```

IDs use each source's native format (`NSR:StopPlace:N`, `KVE:PostalAddress:N`, ...). Missing IDs,
and IDs at or below `usageFloor`, get factor 1.0 - no penalty. The boost is
`1 + alpha * log10(usage / usageFloor)`, applied to raw popularity before the log10 importance
normalization, and tuned in the config (`"usage": { "alpha": 0.5, "usageFloor": 100 }`). With the
defaults, a stop with ~1M boardings gets a ~3x nudge - meaningful but bounded, so airports keep
dominating the top by structural ranking.

### Entrance enrichment (OSM)

Large area features (military areas, parks, quarries, campuses) are emitted at their polygon
centroid, which can be a poor routing destination deep inside an inaccessible area. Set
`useEntrance` on a POI filter to emit an entrance or gate node instead:

```json
{ "key": "landuse", "value": "military", "priority": 1, "useEntrance": true }
```

Candidates are `entrance=*` (except `entrance=no`), `routing:entrance=*`, or a passable
`barrier=*`. When there are several, one is picked by priority: an explicit `*=main` marker >
a pedestrian entrance > a gate > a routable gate > the gate on the most major road, ties broken
by node id. Only features at least 150 m across their longer bounding-box side are considered;
selection is per-feature, so every co-named parcel containing the gate is enriched.

### Safety nets

**`minLines`** guards against silently broken imports - an empty download, a changed upstream
format. Set it per source in the config and `build` fails instead of shipping a degraded index;
the subcommands can override it for one run with `--min-lines <N>` (`0` disables). It counts the
entries *this run* emits, so it is correct in append mode too.

**`--warn-if-stale`** catches frozen upstreams: a rolling URL that stopped updating, a local file
nobody refreshed. Ages come from the server's `Last-Modified` (stamped onto the cached file, so a
warm-cache run still reports the true upstream date) or the file's mtime. Purely advisory - it
never changes the exit code.

**`-d <DIR>`** caches downloaded files - including entries extracted from ZIPs - and reuses them
on later runs; with a warm cache a `municipality` build needs no credentials. Rolling URLs like
`Current_latest.zip` will happily serve stale data from the cache, so pass `--refresh-cache` when
that matters.

## Output

NDJSON. The first line is a header, the rest are place entries. All floats are serialized with
exactly six decimals.

```json
{"type":"NominatimDumpFile","content":{"version":"0.1.0","generator":"geocoder",...}}
{"type":"Place","content":[{"place_id":"KVE-PostalAddress-225678815","object_type":"N","categories":[...],...}]}
```

## Architecture

```
src/
├── main.rs        # CLI entry point (clap)
├── config.rs      # converter.json schema
├── common/        # coordinates and projection (UTM33/SWEREF99 TM -> WGS84), country
│                  # detection, importance scoring, translations, text helpers
├── source/        # one module per source: stopplace, matrikkel, stedsnavn, poi,
│                  # belagenhet, and osm (a 4-pass PBF reader)
└── target/        # NDJSON writer, place_id sanitization, Nominatim schema (serde)
```

Country boundaries ship inside the binary as `data/boundaries60x30.ser`, derived from
[JOSM's boundaries.osm](https://josm.openstreetmap.de/browser/josm/trunk/resources/data/boundaries.osm)
via the [countryboundaries](https://github.com/westnordost/countryboundaries) generator.

## License

[EUPL-1.2](LICENSE.txt)
