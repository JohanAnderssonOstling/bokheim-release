# Metadata catalogue

`metadata-server` resolves ISBNs from the imported SQLite catalogue and serves
`POST /v4/books`. It does not build or read prepared ISBN answer databases.
It retains the existing identity checks, classification priority, provenance,
manual assignments, and bounded work-edition consensus. Policy `books_v47`
causes clients to request enrichment under the direct-resolution policy.

The `builder` feature adds dump import and index commands. Build the service
without that feature to omit import code and dump-processing dependencies:

```sh
cargo build -p metadata-server --no-default-features --profile release-dev -j 13
```

## Prepare a catalogue

```sh
metadata-server import EDITIONS.gz WORKS.gz AUTHORS.gz /absolute/path/catalogue.sqlite
# Optional: add extracted authority evidence to a new catalogue file.
metadata-server import authorities /absolute/path/catalogue.sqlite EVIDENCE.sqlite /absolute/path/enriched.sqlite
```

Choose the final catalogue before building its indexes. Index paths are based on
its canonical path. Indexes contain the source size and modification time;
startup rejects missing or stale indexes. Keep catalogue files unchanged while
the service uses them. All catalogue and index connections are read-only.

New imports use builder schema 13. Edition and work titles are written during
their main import phases. The unused `edition_work_classification` table is
no longer built. Completed catalogues with builder schemas 9 through 12 remain
supported. An unfinished import from an older builder cannot resume: remove
its stale `.building` file, then restart with the same input dumps.

```sh
# Import also creates this supplement. Use this command for an older catalogue
# or a copied/enriched catalogue that needs its own supplement.
metadata-server import-edition-descriptions EDITIONS.gz /absolute/path/catalogue.sqlite
metadata-server import-collections EDITIONS.gz WORKS.gz /absolute/path/catalogue.sqlite --series OTHER.gz
metadata-server index-work-search /absolute/path/catalogue.sqlite
metadata-server index-work-editions /absolute/path/catalogue.sqlite
metadata-server index-authorities /absolute/path/catalogue.sqlite
```

The required files beside the catalogue are:

- `.edition-descriptions.sqlite3`: edition descriptions indexed by work and ISBN.
- `.collections.sqlite3`: collection memberships and edition/work/ISBN links.
- `.work-search.sqlite3`: title and author lookup.
- `.work-editions-v2.sqlite3`: bounded edition evidence and publication-year lookup.
- `.authorities.sqlite3`: independent LC/Wikidata title evidence. This index can
  be empty when the catalogue has no independent authority records.

The authority index contains no ISBN answers or edition-candidate copies.
A publisher/year match resolves any additional edition evidence directly,
including the existing lowest-ISBN fallback. Optional archived provider rows
retain LC-before-LibraryThing priority and the unique-identity checks.

`build`, `reclassify`, `extend-edition-index`, and `index-work-classifications`
are retired. Incremental answer updates, answer overlays, copied provider/build
state, and answer-schema conversion are removed. Existing answer files are
not required and are not changed by this code.

## Run the service

```sh
BOKHEIM_METADATA_WORKS=/absolute/path/catalogue.sqlite \
BOKHEIM_METADATA_DEMAND=/absolute/path/runtime-cache.sqlite \
BOKHEIM_RUNTIME_TAXONOMY=/absolute/path/taxonomy.sqlite3 \
metadata-server serve
```

`BOKHEIM_METADATA_DEMAND` is the writable runtime cache. It retains cover data
and Audible responses. The setting keeps its existing name for compatibility. It must be separate from the
catalogue, every index, and each optional supplement, including hard links.
`BOKHEIM_METADATA_PROVIDERS` can name a read-only archived `provider_result`
database. `BOKHEIM_METADATA_DESCRIPTION_DATABASE` can name a read-only work
description/BISAC supplement from the same dump date.

The catalogue, indexes, and configured supplements share one read-only
connection pool. Each connection attaches the files at startup. All catalogue
and supplement reads within a database operation use its checked-out connection.
Optional inputs use a fixed query schema. ISBN work descriptions use the
configured work supplement; title/author description fallback retains the
catalogue's own work descriptions. Cache separation checks cover every attached
file.

`BOKHEIM_METADATA_ANSWERS` is no longer used. `BOKHEIM_METADATA_BIND` defaults
to `127.0.0.1:8091`. A non-loopback HTTP listener requires
`BOKHEIM_METADATA_ALLOW_PUBLIC_HTTP=true`; production uses a TLS reverse proxy.

`POST /v4/books` uses the generated protobuf contract. `POST /v3/works` uses
JSON title/author queries. Existing cover and audiobook routes remain available.
`/health`, `/health/descriptions`, and `/internal/operations` provide operational
information. Operations report the catalogue size and import time.

The deployment scripts use `works-current.sqlite` and its required indexes.
Run `deploy/provision-metadata-deploy.sh` as root to update the installed service
and activation templates, then use `deploy/deploy-code.sh` for a prepared binary
and taxonomy. Activation retains binary, service-unit, and taxonomy rollback.
It does not select or modify an answer snapshot. Retain the old release files
until the new service has been verified.

## Direct work lookup

Work lookup searches title and author together, including works without
classifications. Build its composite search index once from the immutable import
file used for serving, then configure that source:

```sh
metadata-server index-work-search /absolute/path/authorities.sqlite
export BOKHEIM_METADATA_WORKS=/absolute/path/authorities.sqlite
```

The command creates `authorities.sqlite.work-search.sqlite3` beside the canonical
source path. It normalizes author credits offline and indexes each title with
compatible author search keys. Requests retrieve candidate work IDs directly by
both fields before loading titles or author metadata. Common titles therefore do
not load thousands of unrelated authors. Initials, reordered names, omitted given
names, coauthors and reviewed aliases remain eligible; the existing full-name,
qualifier and ambiguity checks still decide identity. Compact hashed keys only
retrieve candidates: original title keys and complete author credits are checked
before accepting a match. The 4,096 candidate ceiling applies after title/author
filtering. Queries requiring more than 512 author search keys abstain as ambiguous
with truncation.

The search artifact is required for serving. Startup checks
its version and the source file size and modification time; a missing or stale
index is rejected. Rebuild the artifact for changed sources or search-key rules.
Index construction is offline, leaves the source read-only. Work lookup never searches edition records.

Configure this environment variable for `serve` or `evaluate-subjects`; the import
schema must be 9, 10, 11 or 12. Keep the
source file immutable while it is served. Source imports retain works referenced
by retained editions; lookup covers those imported works, not the entire Open
Library work catalogue. All source connections are read-only and use bounded
SQLite caches.

`POST /v3/works` accepts title-and-author queries and returns work IDs:

```json
{"queries":[{"query_id":"0","title":"Emma","authors":["Jane Austen"]}]}
```

Each result has `query_id`, `status`, `matched`, `candidates`, and
`candidates_truncated`. Status is `matched`, `ambiguous`, `no_match`, or
`insufficient_metadata`. Matches contain `open_library_work_id`, `title`, and
`authors`. Missing authors do not establish a work identity. Duplicate work
records and conflicting full author names remain ambiguous; lookup does not
invent an ISBN. A title/author search exceeding 4,096 candidates abstains with truncation;
at most 64 review candidates are returned. Requests contain 1–128 queries.
A complete indexed work source is required at startup.

New imports also build collection index version 3. Supply `--series OTHER.gz`
to `import` or `import-subject-editions` to include structured series names from
Open Library's matching monthly **other** (or all-types) dump. Both the older
`name` field and the newer `title` field are supported. No per-book API requests
are needed. For an existing or copied source, run `import-collections` with the
exact edition and work dumps pinned by that catalogue and `--series OTHER.gz`.
Move any old version 1 or 2 collection index aside before rebuilding it.
Use `--output INDEX.sqlite3` to build on a local disk while reading a mounted
source. Copy the completed index beside the source before deployment.

The command can resume an interrupted build. It checks all input identities,
reads edition series even when the main ISBN/classification import omitted the
edition, and joins work series references to their names. Missing series names
are counted in the output and do not produce unnamed collections. Without a
series dump, unresolved references prevent publication; rerun with `--series`
to complete the same build. Names use the same parser as file ingestion, with
no aliases. Positions are optional. Conflicts do not remove membership.

Enrichment uses exact editions and siblings of one identified work. Conflicting
ISBN and title work identities prevent sibling inheritance. The work's explicit
`first_publish_date` becomes `first_publication_year` in book metadata, separate
from the edition's `year`. It is not inferred from the oldest available edition.
A first publication year later than the file's edition year is not added. The
library upgrade schedules another enrichment pass for existing books. This
change stores and syncs the first year; existing year displays and sorting still
use the edition year.

The same import now stores Open Library, Wikidata, OCLC, LCCN, Google Books,
and Goodreads identifiers. IDs retain the scope of their source record: work
or edition. Open Library IDs use the existing `openlibrary` identifier scheme;
Wikidata IDs use `wikidata`. Both fit the existing custom-scheme wire format.
Identifiers from local files remain first, with duplicates removed per scope.

Edition language, publisher, and publication year fill empty file fields only.
A unique edition must match an ISBN declared for the local book (`Scope::Book`).
Related print ISBNs (`Scope::Edition`), Gutenberg references, ambiguous editions,
and conflicting work identities cannot supply these fields or edition IDs.
Edition identifiers are not borrowed from siblings. Publisher and year reads
reuse the base catalogue's edition tables. Language references come from the
new index. The matching other dump supplies ISO 639-1 mappings such as
`eng` to `en` and `fre` to `fr`, so library filters use standard language tags.
The library upgrade schedules another enrichment pass. No new HTTP or sync
wire version is needed because these fields and identifier scopes already exist.

The same lookup is available without running the HTTP server:

```sh
metadata-server lookup-works authorities.sqlite request.json
```

With the work source configured, enrichment carries the verified work IDs into
every subsequent query. A publisher and year first get a separate edition lookup
within those works; a unique compatible edition retains exact LCC priority.
An unambiguous work can then supply its own declared LCC.

Build the compact edition indexes once for the immutable imported source:

```sh
metadata-server index-work-editions authorities.sqlite
```

This creates `authorities.sqlite.work-editions-v2.sqlite3` beside the canonical
source path. Work lookup opens it automatically, validates the source size and
modification time, and reports `work_editions_indexed` in operations. Missing or
stale indexes are rejected. Build a new index for each changed source; no answer rebuild
is needed. The source stays read-only. Index construction is offline and never
runs inside a lookup. Classified editions are indexed directly by work, with
their titles, subtitles, author credits, canonical ISBNs, years and LCC codes
stored together. Consensus reads this covering evidence instead of joining the
large import tables for each sampled edition. Full title/author checks still
run on the stored evidence. Publishers are read separately only for exact
publisher/year identification. Version 1 artifacts remain available to older
binaries; build the version 2 artifact before upgrading to enable indexed access.
Publication candidates are indexed by work and year before publishers are read.
At most 128 year candidates are checked; a larger set abstains from selecting an
exact edition. Without this artifact, requests inspect at most 512 edition
references across all verified works. A truncated reference set cannot establish
an exact publisher/year identity and may reduce subject recovery.

When work codes are absent or several compatible work IDs remain, enrichment
reads directly classified editions only from those work IDs. It uses at most
32 distinct ISBN/edition observations and examines at most 128 classified
candidate records to allow for duplicate ISBNs and incompatible titles, authors
or volumes. These budgets apply across all matching works, not separately to each.
Selection uses indexed work/edition order in pages of 16. It is a deterministic
bounded evidence sample, not a random population estimate. Unclassified edition
bodies are not loaded. Duplicate ISBNs vote once; missing ISBNs use edition IDs.
More than 128 compatible work IDs causes abstention.

The weighted voting rule runs over the selected observations. Partial inputs with
fewer than eight eligible classified observations abstain. Sample metadata records
the examined count, classification limit and truncation; subject labels say
`weighted edition sample support` when evidence was truncated. Samples cannot
select an ISBN or establish a unique edition. If work evidence abstains, the
existing bounded LC/Wikidata authority lookup can still recover classifications.
Neither outcome restarts the broad edition-title search.

Unmatched work titles and unresolved author conflicts never trigger a broad
edition-title search. Edition records without a verified work are excluded from
title/author recovery; translated edition titles absent from the work index also
abstain. Independent LC/Wikidata authority lookup remains available. ISBN lookups retain
exact edition classifications, including editions without a work link. Policy `books_v34` removes the unscoped edition fallback.
Policy `books_v35` adds indexed edition access and bounded reference scans.
Policy `books_v36` requires indexed title/author candidates for work lookup.
Policy `books_v37` adds covering edition evidence and reuses author counts during
voting. The consensus taxonomy is prepared during startup before the service accepts requests.
Alternative title readings run only after the primary lookup lacks supported
subjects, one at a time, stopping at the first supported alternative.

```text
OL / LC MARC / Wikidata -> imported catalogue + search indexes
    -> direct resolution + optional archived provider.sqlite -> /v4/books
```


## Enrichment policy and external providers

ISBN and title/author results use the same subject selection and projection path.
Readers share the classification loader and exact-edition versus declared-work
priority rule. Identity checks and evidence scope remain explicit: an ISBN
match, a verified title/author match, and sibling consensus have different
requirements.

Lookup stages collect evidence before the returned book is merged. Subject and
identifier projections guide later lookups. A verified edition can supply a new
ISBN, and resolved author names guide the description query. The final merge
applies subjects, identifiers, authors, descriptions, and recording fields in one
place. File identifiers and publishers keep priority over recording data. A stage
failure retains evidence from completed stages. The output policy remains
`books_v44` because this changes the implementation, not the selection rules.

Policy `books_v27` and subject matcher version 149 enforce LCC before BISAC.
A classification that resolves to a non-root LCC subject suppresses automatic BISAC
projection, including imported BISAC codes, inferred genres, and previously
materialized heading mappings. Supported sibling LCC consensus counts as LCC
for this decision even though it is stored as a `unified` subtree assignment.
Reviewed raw-heading mappings and DDC are also fallback evidence and do not
add navigation subjects when usable LCC exists. LCC codes that cannot resolve to navigation do not
block fallback. Original source headings and classification codes remain in
the record; explicit manual navigation assignments remain effective. This
shared rule applies to enrichment, catalog publication, and library reprojection.

The sibling fallback counts only LCC recorded directly on matching editions.
Titles use the existing classification title-compatibility function, including
whole-word title fragments when subtitles differ or are absent. Structural
qualifiers remain protected; fragment matches also check edition, revision and
translation markers. Consensus
does not introduce a stricter full-title requirement. A main-title-only edition
is checked explicitly, so long subtitles cannot exhaust the fragment limit.
Subject retrieval and voting use the same title-aware author checks. Repeated
short/full credits retain the most informative name; conflicting explicit full
names still cause abstention. Verified work links carry alternative and translated
titles into sibling voting, while each edition must still pass author and
volume/adaptation checks. Lookup reads the compatible siblings of identified works
before counting support, including editions under titles with or without an initial
"The". Only the original title candidates can establish an edition identity.
Colon and spaced-slash subtitles supply an explicit main-title lookup before
bounded fragments, so long descriptive titles cannot hide the main title.
Short titles use the same checks and support threshold, with no minimum title length.
Candidates are counted before year/publisher ranking, work/code
deduplication and display truncation; a truncated input search cannot vote.
Duplicate ISBN records vote once, while editions without ISBNs use their OL
edition IDs. Each full call number is mapped to taxonomy subjects before votes
propagate through their ancestors. Each edition has one vote, split equally
across its distinct deepest subjects. Equivalent codes and redundant parent
assignments do not multiply a vote. Each leaf's share also contributes to its
ancestors, allowing subtree support to combine related subjects. Unmapped numeric
codes consume a share without supporting a mapped subject; unclassified records
and inherited work unions never vote. A subject needs 20% of the total edition
vote budget, with no minimum number of supporting editions. An edition with
eight subjects contributes 1/8 to each before averaging across editions.
Retain the deepest qualifying concepts independently in each branch, omitting
redundant parents and top-level roots. If none qualifies, retain the subject with
the highest weighted support, or all subjects tied for that support, again
omitting redundant parents. With no mapped evidence, abstain. Exact ISBN
classifications and a uniquely identified publisher/year edition retain priority.
This agreement estimates support, not independent cataloging decisions.
Subjects use `metadata:edition-subtree-consensus` with the `unified` authority,
store stable `concept:<id>` codes, retain donor edition URLs, and include weighted percentages, donor counts, and
any highest-support fallback in their names. The API also exposes the weighted
support fraction and whether the fallback was used. Each supported subject carries
its `concept_id`; its `path` is display data. Older responses without an ID are
still resolved through their legacy path when materialized.
They never use the manual-assignment source or attach a donor ISBN to the book.

Policy `books_v31` uses concept IDs and canonical navigation ancestry for subject
corroboration, root support, and similarity grouping. Display labels and path
separators do not establish subject identity or ancestry. The runtime keeps its
existing navigation graph cache as ID edges and roots, materializing display paths
only for returned subjects. Projection policy version 153 recomputes local assignments
independently of prepared matcher format version 151. Existing caches labeled 151,
152, or 153 share that format and remain readable without rebuilding.

Declared work classifications are read directly from `work_classification`.
They do not require a separate answer-table index or maintenance command.
Work identities, including misses and ambiguity decisions, are retained for the
rest of each book request. Description recovery reuses a completed lookup only
when its query ID, title and author names match. A change to the author names
requires a fresh lookup. No work results are shared between book requests.

`servers/catalog/tools/rerun-title-author-subjects.py prepare` stages catalog
entries with title/author classification provenance. It removes borrowed codes in
every supported classification scheme
from the requests so previous enrichment cannot stop the new lookup. Its `apply`
command accepts complete corrected results through `books_v26` and changes only subjects in the
staged catalog; original records and responses are retained for review. It
checks request ISBNs against original EPUB identifiers or source metadata,
so ISBNs inferred by an earlier title match cannot establish an exact edition.
By default, entries without replacement classification evidence keep their
prior subjects for review. With `prepare --without-manual`, every entry carrying
any `manual:*` subject control is excluded, and identities and assignments are
exported to `manual-assignments.json` and `.csv`. In this explicit consensus
mode, old borrowed classifications that have no qualifying replacement are
withdrawn; original source subjects and stronger classification sources remain.
Use `--selection-from /path/to/previous/selection.json` to reevaluate the same
entries after a policy change, including entries whose subjects were withdrawn.
The staged result must be reviewed and published before changing the catalog.

Subject enrichment policy `books_v12` used the refreshed record-supported work
classifications and preserves LCC selections through later merges. It also
keeps looking past broad LCC subclasses
such as `B`, `DA` and `BF`. A completed classification must have supported
numeric coverage and resolve beyond the subclass's fallback taxonomy routes.
ISBN and title/author lookup can therefore refine source classifications while
retaining their original LCC codes and raw headings. Unsupported numbers and
numeric codes that still resolve only to a broad parent do not end lookup.
The client subject matcher version is 137: a verified numbered classification
takes precedence over automatic fallback navigation assignments in the same
LCC family, including general numbers that map only to the subclass parent.
Independent branches and explicit manual assignments are preserved.

Title lookup recognizes reviewed author aliases in
`shared/metadata-contract/data/reviewed-author-aliases.json` and explicit Latin
aliases attached to names in another script.
Author lookup keys ignore honorifics at any position and dated biographical
phrases such as `active 6th century`, `born ca. 1851` and `fl. 1695-1711`.
These rules preserve displayed credits, name initials and generational suffixes.
Full religious titles (`Saint`, `Father`, `Sister`, `Brother`, `Rabbi`, `Swami`)
and `Mahatma` are ignored wherever they occur. Abbreviated `St.` is handled
through reviewed aliases for Augustine of Hippo and Benedict of Nursia;
it remains part of surnames such as `St. John`. `Sr.` still means `Senior`.
`General` and `Baronet` are also ignored. Additional abbreviations
(`Gen.`, `Lt.`, `Maj.`, `Sgt.`, `Adm.`, `Brig.`, `Bt.`, `Bart.`, `Fr.`)
require a printed period so given names such as `Gen` and `Bart` remain intact.
Parenthesized contributor roles such as `(Translator)` and `(Editor)` are
excluded from lookup keys; other parenthesized names and aliases are retained.
Verified parenthetical initial expansions such as `Stanton H. (Stanton Henry)
King` produce a full-name lookup spelling, preserving the stated name as a
constraint. Short/full credits can omit given names only when a shared full
given name, surname and complete/main-title agreement support the match.
Conflicting stated names, initials and suffixes remain distinct; conflicting
donors are checked before classification voting and work deduplication.
Shortened-name matches recover classifications without attaching a donor ISBN.
A sole donor must supply its own edition classification; inherited work codes
need multiple matching edition records.
Conjoined personal credits inherit a shared surname (`Grace and Harold
Johnson`), and identified collective credits can omit the leading `the`
(`the Three Initiates`). These rules change lookup evidence, not displayed
credits, and use the existing title index.
Biographical labels are removed only when followed by a recognized date or
century expression. Title matching checks structural qualifiers in the full
title, including subtitles. Gutenberg identifiers in either
`/ebooks/NUMBER` or legacy `/NUMBER` form suppress edition-year ranking and
automatic print-ISBN attachment; the source's displayed year is preserved.
Editions sharing a work keep representatives of differing normalized code
sets, so the first indexed edition cannot hide other subject evidence.

Broad title/author searches without publisher or year corroborate numeric LCC
using distinct exact-edition records before collapsing candidates. Large
searches (at least ten classified editions) require two votes per subject route,
or a 90% dominant root/route with every secondary branch at most 10%. Sparse
searches preserve exact classifications and keep inherited routes only where
edition evidence supports them. Without mapped edition evidence, inherited
work codes spanning unrelated routes remain unresolved. This limits leaks from
translations, adaptations and erroneous cataloging; agreement remains a
heuristic rather than proof that a classification describes the local file.

Earlier policies added supported BISAC subjects from reviewed source headings
alongside numeric LCC. Policy `books_v27` supersedes that behavior: source-heading
and BISAC navigation is used only when usable LCC is absent. Only `dc:subject` and `catalog:*` headings with
no authority or LCSH authority qualify. Full headings must agree; history and
criticism qualifiers are not stripped. Reviewed literary criticism headings
map to criticism. Explicit final LCSH form subdivisions (`-- Fiction`,
`-- Juvenile fiction`, `-- Biography`, `-- Poetry`, `-- Humor`) can provide a
broad form category when no more specific reviewed mapping exists. Short-story
headings use the curated Short Stories category through the shared reviewed
rules below. Vague labels such as `Nonfiction` remain unresolved.
Christian apologetics additionally requires an explicit Christianity heading;
library-specific digital preservation and archive mappings require library
context. Original source headings remain.

Policy `books_v13` additionally uses the 24 approved exact mappings in
`shared/subject-projection/data/reviewed-source-headings.json`. This same table
is part of ordinary subject projection, including new imports and library
reprojection; it is not a catalog-only correction. Each complete raw heading
selects one existing concept ID. Destination paths in the rule file are optional
authoring annotations; current navigation paths come from the active taxonomy.
Only case and whitespace
are normalized: punctuation, dates and subdivisions remain significant.
Duplicate normalized inputs and IDs absent from the active navigation graph
remain unresolved. Competing subdivision mappings use taxonomy ancestry to
retain a single most-specific concept, leaving unrelated candidates unresolved.
Unreviewed headings and unsupported raw LCC codes are not
given guessed destinations, and no taxonomy categories are added.
Enrichment retains the original headings and returns derived `unified`
subjects with `metadata:source-heading:` provenance and `concept:<id>` codes.
The matcher validates these derived subjects against the approved heading and ID,
and continues to accept older path-based codes when they resolve to that ID.
The catalog's read-only `catalog DIR recover-source-headings` command uses the
same subject constructor for backfills. It reads one JSON subject array per
line and returns the approved derived subjects, without editing the catalog
or contacting metadata providers.

Policy `books_v17` and matcher version 142 add 44 reviewed English exact
headings from the catalog, for 91 scoped rules in the shared table. Each new
rule requires its reviewed source (`dc:subject` or `catalog:unglue.it`);
derived subjects must retain that original source to qualify. The additions
include literary genres, forms and clear topical headings. No Swedish aliases
or new taxonomy categories are added. Explicit LCC classifications continue
to suppress raw-heading inference. When a reviewed heading names an ancestor
of another supported assignment, only the more specific route is projected;
explicit manual assignments remain visible.

Policy `books_v18` and matcher version 143 also use the reviewed broad LCC
mappings in `20261014_route_broad_catalog_lcc.sql`: `D` selects History, `CT`
selects Biography, and `PZ` selects Literature. The broad `PZ1..PZ90` range
also selects Literature instead of the excluded Genres umbrella. Bare `PJ`
and `PL` select Language without guessing a specific language. Existing
numbered selectors and narrower ranges are retained. These are taxonomy
selector changes; original catalog subject declarations are preserved.

For repeatable evaluation against the source catalogue, without deploying or
calling artwork/recording providers:

```sh
BOKHEIM_METADATA_DEMAND=/path/to/scratch/demand.sqlite \
metadata-server evaluate-subjects /absolute/path/catalogue.sqlite request.json > results.json
```

The evaluation command reads JSON book facts; `/v4/books` uses the generated protobuf contract. Every book must have
`needs_cover: false` and `recording: null`; the command processes internal
batches of eight through the same enrichment implementation. The catalogue opens
read-only; use a separate scratch demand database. Measure projected subject
placement rather than `found`, which can also mean other metadata was found.

Descriptions, author identity, ambiguity, provenance and per-book merge behavior
stay deterministic for the same file facts and catalogue.

Audible discovery keeps the embedded-ID, API-search, and website-search order.
Each stage uses one hydration and selection step. The final response reuses that
selection. Both chapter adapters decode directly into the shared chapter model;
Audnexus retains its stricter identity, accuracy, and child-list requirements.
Chapter validation retains the existing size, depth, overlap, coverage, and runtime
limits.

Audible discovery uses live requests with a six-hour bounded memory response cache. Valid Audnexus
book responses and verified accurate chapter timelines persist permanently in
the `audnexus_response` table in `BOKHEIM_METADATA_DEMAND` (normally `demand.sqlite`).
The full URL identifies a response, including its ASIN, region and endpoint.
There is no expiry, row limit, byte budget or eviction for these disk records.
Cache hits bypass network pacing and recheck the recording identity and chapter
validation before use. Invalid book responses, inaccurate or incomplete chapter
timelines, and failed requests are not saved.
Only requested responses are loaded into memory; the cache survives service
restarts and catalogue updates. Include this database in backups.
SQLite operations run on blocking workers. Artwork lookup also reuses saved
Audnexus book metadata. No new environment variable or external database is needed.

Completed supported recording decisions also persist permanently in
`recording_match` in the same database. The key includes the full recording
request (title, credits, ASINs, duration and chapter evidence), provider origins
and `RECORDING_MATCH_POLICY`. The full serialized input is checked alongside its
hash. Bump that policy when recording selection, parsing or chapter-plan rules
change. A changed recording never reuses a different input's decision. Only
supported decisions are saved; unavailable, ambiguous and unmatched requests
remain eligible for discovery. Cached decisions return the original response
without provider discovery or an outbound lookup slot. Concurrent identical
lookups coalesce and recheck the cache after waiting.

Uncached audiobook requests wait for one of two shared discovery slots rather
than immediately failing because a batch contains more than two audiobooks.
Discovery has a 45-second deadline after acquiring a slot; queueing does not
consume that provider budget. Network requests retain their eight-second
timeout and are paced independently per provider origin. Each recording's chapter
lookup is attempted once per discovery request across all fallback phases;
failed chapter lookups remain retryable on later requests. The client still
receives a single complete enrichment response.

The client submits enrichment requests concurrently without a client-side
concurrency cap. Ordinary books retain the eight-book API payload size;
audiobooks are submitted individually so recording discovery cannot hold up
other books in the same response. Completed requests are persisted immediately,
and newly discovered files join the running queue while earlier requests are
in flight. The metadata connection has an eight-second connect timeout; the
server owns provider deadlines so time spent queueing does not cancel valid
lookups. Missing-cover recovery also runs alongside metadata enrichment.

For older clients and catalog tools, the server can resolve cover artwork:
ISBN candidates are tried against
Open Library with a shared one-request-per-second limit, and selected Audible
artwork is fetched from Audible. Confirmed bytes persist in `demand.sqlite` and
`/v4/books` returns one reference fetched from `/v3/covers/{id}`. The policy is
`books_v37`. Successful client answers are immutable.
Library clients send `needs_cover: false` for every book and look up/download
missing artwork directly on the device: Open Library by ISBN or title/author,
and Audible by ASIN when recording artwork is needed. Bibliographic and recording enrichment still use `/v4/books`. Existing embedded or downloaded
art is retained. Direct browser image downloads remain subject to the provider's
CORS headers.
Catalog tools can request server-side covers by setting `needs_cover` explicitly.
Cached artwork presence is checked without loading image bytes. Confirmed cover
misses persist for 24 hours; transient provider failures are not negative-cached.
Concurrent requests for the same cover coalesce. Download starts retain the shared
one-request-per-second pacing, while up to four bodies can download concurrently.
The pacing lock is released before the HTTP request. A shared HTTP client reuses
connections, limits individual requests to eight seconds, and each provider cover
lookup has a 12-second budget including queue time and alternative ISBNs. Cover
SQLite reads and writes run outside the asynchronous worker threads. Current
library clients continue retrieving artwork separately from metadata.

Book enrichment uses the versioned protobuf envelope and media type from `protobuf-wire`.
The schema is generated at `shared/metadata-contract/src/books/books.proto`.

Routes: `/v4/books`, `/v3/covers/{id}`, `/health`,
`/health/descriptions`, and `/internal/operations`. Operations reports the books
endpoint counters and processing totals; it has no duplicate service counters.
