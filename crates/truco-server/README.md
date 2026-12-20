# truco-server

Thin HTTP adapter over `truco-engine`.

## Route Families

- Stateful routes keep `MatchState` in an in-memory store keyed by match id.
- Stateless routes accept explicit `MatchState` payloads and return derived results.
- Bot-backed stateful routes add service-side seat metadata and can auto-advance a random bot.

Both route families delegate to the same core operations so there is only one engine behavior surface.

## Bot Flow

The first playable bot path is:

1. `POST /bot-matches`
2. `POST /matches/:id/start-hand/random`
3. `GET /matches/:id/players/:player/view`
4. `POST /matches/:id/actions`

For bot-backed matches, the service auto-runs bot turns after random hand start and after human actions until control returns to the human player or the hand ends.

Clients can retrieve one coherent view of a hosted match through
`GET /matches/:id/session`. It returns `metadata`, `state`, `public_view`,
`player_view` for the human seat, and `legal_actions` derived from the same
committed state. Between hands or after a match finishes, `legal_actions` is
an empty array. The route uses the same owner header as the existing views
and does not renew idle activity.

Send `x-truco-session-snapshot: true` on the `actions`, `bot-turns`,
`start-hand/random`, or `resume` POST routes to receive that same combined
response. A mutation response describes its own committed state, including
any automatic bot turns, even when another tab has a queued action. Without
the header, these routes retain their previous response formats.

## Intended Use

- Use stateful routes for the app while we build the first playable product.
- Use stateless routes for tooling, debugging, tests, and reproducible workflows.

## Current Project Role

This service is no longer just future-facing infrastructure. It is already part of the real playable web path:

- the Next.js app talks to it through the backend-for-frontend
- bot-backed stateful matches power the current human-vs-bot loop
- exploration and notation tooling in the lab also depend on it

So service changes should now be evaluated partly through product-flow quality, not only through backend cleanliness.

## Development

Run the service:

```bash
cargo run -p truco-server
```

Override the bind address:

```bash
TRUCO_SERVER_BIND=127.0.0.1:4010 cargo run -p truco-server
```

## Session Lifecycle Config

The service reads these env vars at startup to control hosted live-session
expiry and abuse limits:

- `TRUCO_SESSION_IDLE_TTL_SECONDS` — idle timeout for hosted matches. `0`
  disables idle expiry.
- `TRUCO_SESSION_MAX_ACTIVE_PER_SUBJECT` — max active matches allowed for one
  anonymous browser subject. `0` disables the cap.
- `TRUCO_SESSION_CREATE_RATE_LIMIT_WINDOW_SECONDS` — rolling rate-limit window
  for match creation per anonymous browser subject.
- `TRUCO_SESSION_CREATE_RATE_LIMIT_MAX` — max match creations allowed inside the
  rolling window. `0` disables the rate limit.

Defaults are environment-sensitive:

- outside production (`NODE_ENV!=production`): idle expiry disabled and quotas
  relaxed
- in production (`NODE_ENV=production`): 30 minute idle TTL, max 5 active
  matches per subject, and max 10 creations per 5 minutes

Only unfinished matches count toward the active limit, including the interval
between hands. A completed match releases its slot immediately. Its final
state and metadata remain readable for 30 minutes from completion, and the
runtime bot is released. The result expiry is fixed even if the result is read
or resumed. Unfinished matches renew their idle window after an accepted
mutation or an explicit `POST /matches/:id/resume` with the normal owner header.
Read-only routes never renew the window.

When a hosted match expires, stateful routes now return `MATCH_EXPIRED` with
HTTP `410 Gone` so the Next.js BFF and UI can surface expiry as a first-class
state. Expired matches retain that status for five minutes from the first
expiry transition. Subsequent session access or match creation removes older
expired entries, after which the routes return `MATCH_NOT_FOUND` (HTTP 404).
Match creation also removes elapsed creation-rate-limit history for all browser
subjects. Creation history is only recorded when the rate limit is enabled.

Mutating requests for the same hosted match run in sequence, including any bot
turns that the mutation triggers. Read-only requests can retrieve the last
committed match state while a mutation is in progress, and other matches remain
independent. An in-flight mutation whose match expires before it saves returns a
match expiry or not-found error instead of restoring the match.

### Starting and replacing matches

`POST /bot-matches` accepts optional `start_hand: true` to deal the first
random hand and advance opening bot turns before publishing the session. When
omitted, the legacy create followed by `POST /matches/:id/start-hand/random`
continues to work. `POST /bot-matches/seeded` always creates a playable hand.
Both creation routes also accept these optional fields when `owner_subject`
is supplied.

- `request_id` identifies a start attempt within that browser subject. A retry
  returns the existing match with its current state, even if capacity or the
  rolling rate limit has been reached. Retries are recognized while that match
  record remains in memory.
- `replace_match_id` identifies an existing match owned by that browser. The
  server reserves its slot during creation, permits replacement at capacity,
  and retires the previous unfinished match only after the successor is ready.
  If the predecessor advances concurrently, the replacement returns
  `MATCH_CHANGED` (HTTP 409); otherwise a failed start leaves the prior match
  available. An existing completed result is retained for its normal TTL.

Both routes serialize starts from the same owner before expensive work. A
successful distinct start consumes one rolling-rate entry, including a
replacement, while a failed or replayed start consumes none. The numeric
production limits are unchanged. `SESSION_LIMIT_REACHED` (HTTP 429) includes
`matches`, a list of that owner's unfinished tables with `match_id`, `score`,
`human_player`, `bot_kind` and `idle_seconds`. `RATE_LIMITED` (HTTP 429) includes
`retry_after_seconds`. Start latency, failure reason, retries, expensive start
attempts, and successful resume age and bot type are logged without browser
or match identifiers. The service stores matches in memory, so links can be
lost sooner if the service instance restarts.

## Solver Opponent (Policy Artifacts)

The `solver` hosted bot kind plays the solved CFR average strategy from
mmap-ed policy artifacts. Configuration:

- `SOLVER_POLICY_DIR` — directory containing `manifest.json`
  (`truco-policy-bot/v1`) plus one `.tpb` file per solved
  `(score, turnup class, dealer)` profile, produced by
  `solve export-bot-policy`. Unset or unloadable ⇒ the solver opponent is
  unavailable and creating a solver match returns `SOLVER_BOT_UNAVAILABLE`
  (HTTP 409). `GET /engine/solver-bot` reports `{ enabled, profiles }` so the
  frontend can gate the launcher option.

Cold policy initialization is performed on a blocking worker. Concurrent
requests share one load attempt, and a failed attempt can be retried by a
later request without restarting the process. A successful store remains
shared for the lifetime of the process. Policy decisions that may read cold
mmap pages and seeded hand construction also run on blocking workers so slow
storage or computation does not stall unrelated async requests.

Matches against the solver must start at 10×10 (the earliest score whose
entire remaining game is solved — every continuation lands in the solved
mão-de-onze row or ends the match). The Next.js BFF enforces that starting
score when the solver kind is selected. Decisions outside the covered region,
or at info sets missing from the artifacts, fall back to the heuristic bot and
log a `solver bot fallback` line to stderr.

### Seeded Matches (Study Lab → Live)

`POST /bot-matches/seeded` hosts a live match starting from a specific
study-lab position instead of a random deal. It is atomic: the specified
hero (and villain) hand is dealt, the analyzed line is replayed verbatim onto
the engine, and the bot resumes from that exact node in one call, so the
hosted match's observed-action log is faithful from birth (including
resolved raises the exported state alone forgets).

Request body is `CreateBotMatchRequest`'s bot options (`bot_kind`,
`bot_profile`, `bot_model`, `api_key`, `seed`, `owner_subject`) flattened
with a seed spec:

- `score`, `dealer`, `vira_rank`, `human_player` — the position's game state.
- `hero_hand` (optional) — the human's three cards as abstract class indices
  (0..=12). Omit to sample the human's unspecified cards from the same
  line-conditioned posterior as the villain's; committed plays stay fixed.
- `villain_hand` (optional) — the bot's exact hand as class indices, when the
  lab pinned it. Omit to sample it instead.
- `history` — the replayed line so far, each entry
  `{ seat, kind, class?, to? }` (a play carries `class`, a raise carries
  `to`; accept/fold/eleven actions carry neither).

Villain sampling, reported back as `villain_sampling`:

- `pinned` — `villain_hand` was given; dealt exactly.
- `posterior` — no pin; sampled from `prior(hand) × Π σ*(observed villain
  action)`, i.e. the combinatorial deal prior weighted by the equilibrium
  likelihood of the villain's actions along the replayed line, computed from
  the mounted policy artifacts.
- `prior` — no artifacts mounted, or the line has zero equilibrium mass
  (fully off-equilibrium); sampling degrades to the deal prior alone and
  says so rather than pretending otherwise.

The `solver` bot kind additionally requires artifact coverage of the spot;
without it the call returns `SOLVER_BOT_UNAVAILABLE` (HTTP 409), same as a
normal solver create. Any other bot kind (e.g. `heuristic`) works without
artifacts. A malformed spec or a history that does not replay onto the
engine returns `INVALID_SEED` (HTTP 400). Session quotas and rate limits
from "Session Lifecycle Config" apply the same as a normal create.

## Dev-Only Hosted Routes

The service disables dev-only hosted routes when `NODE_ENV=production`. That
includes exact state/spec replacement, manual hand injection, bot action
overrides, and private views for a non-human opponent. Outside production these
routes default on for local tooling; set `TRUCO_ENABLE_DEV_ROUTES=false` to
turn them off in a dev build.

### Solution resume

An owned, unfinished solver session snapshot includes an opaque `checkpoint`.
The same anonymous subject can POST it as JSON to `/matches/:id/resume`.
Live state always wins. Once idle memory expires, recovery uses the ordinary
start lock, active limit and creation quota. It restores the dealt position,
pending decisions and observed hand log without running the bot. Future
unobserved random choices use fresh randomness. No provider keys or policy
artifacts enter the save. Legacy resume without a checkpoint is unchanged.

For recovery across replicas and restarts, supply the same dedicated
`TRUCO_CHECKPOINT_KEY` (32 random bytes, unpadded base64url) via the runtime
secret manager. Without it the key is process-local. Rotation invalidates
old saves. The authenticated data binds each save to the owner, match and
format. Keep checkpoints out of URLs and logs. The server retains no durable
revocation list. After tombstones expire, an owner who separately retained
an earlier valid checkpoint can restore that position. This is for private
practice games, not authoritative competitive records.
