# mogwai run configuration

Pass a TOML file explicitly with `mogwai serve --config PATH`; omission uses
built-in defaults. Unknown keys and malformed values fail startup.

The lifecycle keys are `run_duration_ns` (zero means no declared completion)
and `warmup_ns` (the uniform servable span before the run starts). `warmup_ns`
was formerly `backfill_horizon_ns`: an operator carrying an old file renames the
key and keeps the value, since the span it names is the same one. Every river is
materialized on first read; none is warmed before readiness, so the first request
to name a river waits for that river's whole warmup span to be generated.
`/clock` names the resulting `data_origin_ns` and `warmup_ns` and answers on the
run's clock, taking no parameters.
`/trades` and `/quotes` refuse a start below the floor or beyond the run
present, and clamp an end past it. They do not refuse an unfamiliar symbol:
resolution is total, so any wire-legal label names a river this run will serve.
What they still refuse with `400` is a label that is not a legal symbol, a
shape this run's `[balances]` cannot fund, a shape the resolved configuration
makes invalid, and a run that has already materialized its river cap.

Symbols are labels and match case-exactly on the wire, even though
`[symbols.*]` keys and preset names resolve case-insensitively - `mnq` and
`MNQ` are two distinct rivers. The readiness record
names no symbol, so a consumer takes the labels it wants from its own
configuration; `/instruments` reports the configured shapes unioned with every
river materialized so far. `/quotes`
returns only BBO publications whose `ts_event` lies in the inclusive requested
window. It does not synthesize a leading governing quote when the window begins
inside a parent burst; callers needing that earlier book request an earlier
start. The WebSocket feed does not have this boundary issue because connection
setup sends the current BBO snapshot before later tape frames.

`seed` (absent means a fresh `u64` is drawn at launch, capped at `i64::MAX` so
it round-trips through TOML) is the run's single source of randomness. The fill
band has one run-level stream, while every requested symbol gets its own river,
derived from the seed and label. Two symbols therefore have genuinely
different rivers even when they resolve to the same shape. Nothing else in a run
is random. The tape's origin is the fixed constant `TAPE_ORIGIN_NS = 0`; the
run proper begins one `warmup_ns` later on the same axis, so a run is a pure
function of `(seed, config)` for a given build and fingerprint, and one served
symbol's river is a pure function of `(seed, config, label)` plus whatever
generator havoc the boarding passenger asked for, which is the one part of a
river's identity that arrives on the upgrade rather than from the config file.
There is no
wall-clock input to a run's identity left: every boat is placed at that same
fixed origin whenever it is placed, so a river's path does not depend on when, or
whether, anyone connects to it. The only clock key is `speed`,
which paces delivery against wall time but never decides which tick is
served - a boat placed some way into a run is therefore permanently behind the
venue clock, and its own frames are where a passenger sees that: `/clock` reports
the run and says nothing about any boat. `speed = 0.0` is
unpaced delivery, not a stopped clock - the underlying sim time still advances
at wall rate. `venue_heartbeat_ms` sets the venue-originated liveness
cadence; zero disables it.

The heartbeat period is simulated time, so `speed` divides it: 1000 ms at speed 100
is one beat per 10 ms of wall time. It is floored at 5 ms of wall time, whatever
the configuration says. The cost of a beat - a serialization, a channel send, a
writer wake - does not shrink with `speed`, so without the floor a high speed
turns the heartbeat into a timer-granularity loop pushing frames the peer has to
read. Liveness needs a frame now and then rather than one per timer tick, so
nothing about the signal is lost; what it means is that a configured period
below `5 ms / speed` is served at 5 ms rather than as written.

## Accounts that outlive their connection

The keys below are the operator's half; `docs/accounts.md` is the consumer's,
covering how an account is opened, named, frozen, evicted and read.

An account is the consumer's and outlives the socket that named it, so a consumer
returning with the same id resumes its own ledger. Two keys govern what that
means, and both are reported on the readiness record so a launcher never has to
infer them.

`reset_account_on_reconnect` (default `false`) decides whether a returning
consumer gets its ledger back or a clean one. False, the default, is what makes a
reconnect a continuation - kill a worker holding a position, start it again,
find the book where it was left. Set it true when a batch reuses ids across
independent experiments.

`account_ttl_ms` (default `0`, meaning never) is how long an unattended account
survives before the venue collects it. While unattended an account is frozen: it
is not swept, its positions do not mark, its funding does not accrue and its
policy cannot liquidate it. That is deliberate - mogwai exists to exercise a
consumer's live path, not to run an account nobody is trading - and it means a run
spanning a disconnect has a gap in its risk history. Set the TTL longer than the
slowest restart any consumer performs; a collected account is gone, and the next
socket presenting that id opens a clean ledger.

The span is wall time rather than simulated, because a frozen account has no
simulated clock: the boat carrying one wound down with the last socket.

Two things happen when a socket returns to a frozen account. Every surviving
order resumes scanning from the returning boat's clock, since the departed one's
frontier sits in the new cursor's future. And whatever the account held off the
river the new socket bound - resting orders, positions - is retired, because the
returning connection can neither see nor close it.

While a consumer is attached, an order on a symbol none of that account's own
cursors is reading is cancelled rather than left resting: nothing could ever
fill or expire it, and the consumer is there to be told. Another account riding
that symbol does not keep the order alive - the sweep decides an order only for
an account seated on the due boat.

History synthesis runs four `/trades` or `/quotes` requests at a time per run. A
slot is held until the response has been written, not merely until synthesis
finishes, so the ceiling bounds resident response bytes as well as CPU - near
41 MB across four full pages.

**A fifth request waits for a slot rather than being refused**, for up to 30
seconds. The cap bounds resident pages, and a waiter holds no page, so waiting
costs the bound nothing - while refusing costs the consumer a great deal: a
refused history request is a warmup that did not happen. The adapter answers a
refusal as a failed request, nautilus's `DataRequestFailed` naming the venue's
reason and carrying no payload, so a nautilus strategy sees it as a failure
reason in `on_data_response` rather than as a window. When the gate was first
built nautilus had no such channel, and a refusal reached a strategy as a quiet
window, indistinguishable from a tape that genuinely printed nothing. Seeing the
refusal is better than misreading it, but a run that cannot warm up still cannot
trade, so the gate still waits.

That mattered more than the headline suggested, because one history request is
not one request: the venue serves no bars, so a consumer pages `/trades` and
aggregates locally, and the attach topology exists to point tens of runs at one
venue. A
boot storm is dozens of runs taking dozens of sequential pages against four
slots, so ordinary paging fired the gate constantly and silently.

Two things still answer 503, each with its own body naming its condition and
both meaning the venue is genuinely saturated rather than merely busy: a wait
that outlives its 30 seconds, and more than 128 requests already waiting for a
slot (a request holding one has stopped waiting and no longer counts), which is
the fail-fast bound that keeps the queue from becoming a way to accept
everything and answer nothing. Both carry a `Retry-After` header derived from
the wait bound. A consumer that sees either should treat it as real overload -
stagger its boots - and never as an empty window. Over the adapter's own socket
the same two conditions arrive as a correlated history refusal rather than a
`503`, and reach a nautilus host as the failed request described above.

The three numbers are published as `mogwai_protocol::http`'s
`MAX_CONCURRENT_HISTORY_SLOTS`, `HISTORY_SLOT_WAIT` and
`MAX_QUEUED_HISTORY_REQUESTS`, and the venue enforces them from there. The wait
runs from the venue's receipt of the request and covers the wait alone, so a
client timeout that should let the venue's refusal reach it has to be
`HISTORY_SLOT_WAIT` plus a margin for the synthesis and transfer, measured from
its own send. One equal to the wait always gives up first.

The fill band is `fill_band_vol_mult` and `fill_band_max_ticks`. Every resting
limit draws a trigger price uniformly from `0 ..= band_ticks` ticks away from
its stated price, where `band_ticks` is `fill_band_vol_mult` times the tape's
trailing realized volatility scaled to a 60-second horizon, clamped to
`fill_band_max_ticks`. `fill_band_vol_mult = 0.0` degenerates to a strict
through-at-the-stated-price fill. The default is `0.005`, selected by
a volatility probe: it samples 128 readings at a 10-minute stride, requires no
more than one percent cold-window refusals (currently zero), and picks the
smallest multiplier whose median implied band lands in the usable 3-to-100-tick
window. On the committed BTCUSDT fingerprint `0.005` reads a median band of 4
ticks and a p90 of 8. It replaced `0.5`, which was fitted to the print-layer
tape and implies a median 439 ticks at the raw-fill cadence - past the clamp, so
the band stopped tracking volatility at all. `fill_band_max_ticks` defaults to
`200`.
`fill_sweep_interval_ms`
is how often the run re-checks its resting limits against the tape; the sweep
is the only thing that ever fills a resting limit or delivers a market order's
slipped fill unsolicited, so boot refuses a zero interval.

Config never declares the run's instrument. A run serves whatever symbol a
consumer asks for; what config supplies is the shape each requested label
resolves to, and one boot label so a run has a river under a boat before it
announces readiness.

Instrument resolution has three layers: a preset bundle, default knobs from
`[instrument]`, then knobs from the matching `[symbols.<SYM>]` table. This
resolution is total - a label with no `[symbols.*]` table and no matching preset
name resolves `[instrument]` over the operator's `preset` or over NVDA.
The top-level `symbol` names the default label - what a request that carries no
symbol binds - and nothing else; it receives no boat and no early warmup. If
absent, the default bundle's NVDA symbol stands. An explicit per-symbol `preset`
beats a default `[instrument]` preset, which beats a preset matching the symbol,
which beats the NVDA default. Symbol-table lookup is ASCII case-insensitive, and boot refuses
two table keys that differ only in case. `[instrument].symbol` is refused:
overlays carry knobs, while the top-level key carries the default symbol.

Boot resolves and validates every shape the config names - the default symbol and
every `[symbols.*]` table - funding currencies included, and refuses startup
over any of them. It additionally resolves each shipped preset and the
unconfigured fallback, but only records an unfundable settlement currency there
rather than refusing: barring a USD-only operator over the unfunded USDT that
the shipped BTCUSDT preset settles in would make the venue harder to launch
than to use. A request landing on one of
those barred shapes is refused at bind or at the history poll instead, naming
the currency to add to `[balances]`.

Every configured shape is reported by `/instruments`, and every river a socket
bind or a history poll materializes joins the list. Any river can carry a boat: the first socket on it places one, and no river
carries one before that. A run retains at most 256 materialized rivers and never evicts them.
The first request to name a cold river - a socket bind or a history poll -
synchronously generates that river's whole warmup span, so it can be slow and
allocate up to that river's checkpoint ceiling. That cost is paid inside the
request and out of the run's declared duration, for every river alike. A malformed
or unfunded `[symbols.*]` table refuses startup even when nothing ever asks for
that label, so a typo cannot wait to surface as a runtime rejection.

A `[symbols.NAME.class]` table names one of six `kind` values, and the choice
decides how holding the instrument moves the ledger rather than merely how it is
labelled:

- `spot` with `base` and `quote`. Credits the base asset as a currency balance,
  which is right for crypto spot where the base is money you can spend.
- `forex` with `base`, `quote`, `multiplier`, `pip_size`, `point_size`,
  `rollover_minute_utc`, `swap_long` and `swap_short`. It is a marked leveraged
  position and requires a notional margin table. Point size must divide pip
  size exactly. At each crossed rollover minute, the venue credits absolute
  notional at the mark times the side's own swap rate; a negative rate is a
  charge. The rate carries the whole sign, and the position's does not enter it
  a second time: `swap_short` is what a short is paid or charged, so a negative
  `swap_short` debits a short rather than crediting it. This is the opposite of
  the perpetual funding convention below, where one rate has to debit a long
  and credit a short and therefore rides on signed notional.
- `equity` with `currency` and an optional `multiplier` (one share per contract
  by default). Held as a position, paid for in cash. Not a spot pair with the
  ticker as its base: that puts shares in the ledger as money.
- `future` with `underlying`, `settlement_currency`, `multiplier` and
  `asset_class`. Whole contracts only.
- `perpetual`, the same fields plus `funding_interval_ns` (eight hours by
  default) and `funding_rate`, the zero-premium interest a long pays a short
  each interval. Negative reverses the direction. Optional `index_symbol`
  names another symbol whose last mark is the index; when that mark is
  available the live rate is `clamp(interest + (mark - index) / index,
  +/- funding_clamp)`. `funding_clamp` of zero (the default) means no cap.
  Absent an index mark the premium is zero and the rate is exactly
  `funding_rate`, which is also what a perp-only venue produces: reading an
  index never spends a river nobody asked for. Sizing may be fractional,
  unlike a listed future, because that is what crypto perpetuals actually do.
- `inverse`, coin-margined: `settlement_currency` is what moves and
  `quote_currency` is what the contract is priced in. The two must differ.

`[symbols.NAME.margin]` takes `initial_per_contract`, `maintenance_per_contract`,
`breach_action`, and a `basis` of `per_contract` (the default) or `notional`.
Per-contract is a fixed amount of settlement currency whatever the price, which
is how CME states a performance bond. Notional is a fraction of notional, so the
requirement moves with the price - ten-times leverage is `initial = 0.1`. That is
the leveraged account forex, crypto margin and Reg-T equity margin need.

`[regime]` selects the single run-wide baseline regime. A passenger can fork a
separate river with the `surge_*` websocket keys in `docs/havoc.md`; the arm is
part of river identity and changes no shared water. `[balances]` is the
opening balance every account is funded with when its consumer names none - not
the balance of one shared ledger. A consumer that wants its own size opens an
account with `POST /accounts`, naming an id and its balances; a connection that
never does is served under the default account on these values.

An empty `[balances]` table deliberately selects an unfunded, permissive
default account. Its ledger starts at zero and fills may drive balances
negative; submits and amends are not refused for insufficient funds. Any
non-empty balance table selects the funded mode for the whole account, where
the engine enforces available funds in every currency. This choice is fixed
when the account is constructed: later fills creating balance rows do not turn
an unfunded account into a funded one. Accounts opened through `POST /accounts`
cannot select the permissive mode because that route requires at least one
funded currency.

The permissive mode is the venue's; a nautilus host does not share it. The
venue reports no balance row until a fill or a resting order's hold creates
one, and keeps reporting it, at zero once nothing is left, for the life of
the ledger. Nautilus's risk
engine reads a missing row on a cash account as zero free balance, so every
opening buy is denied on the host's side before it reaches the venue, unless
the host's account allows borrowing. A balance the venue drives negative is
also refused by a nautilus cash account, which then keeps its last accepted
state. Pair the unfunded mode with `account_type = "margin"` on the exec
client; `reference/nautilus.md` has the detail.

The same risk engine also counts an order it has approved but the venue has not
yet accepted against free balance, so a host that submits several buys in one
breath can have a later one denied locally although each fits alone and the
venue would have taken them all. The count ends when the order is open or
closed in the host's cache, so a delayed or dropped acknowledgement, or a venue
blackout, keeps it held. An amend is checked against the account alone.

`oms_type` is `netting` (the default) or `hedging`; the venue supports both
styles, one per run - every account inherits the run's choice, per
`docs/oms-types.md` - it refuses a consumer over neither, and `/health` reports
the run's choice.

`account_id` names the default account - the one a connection naming none is
served under - and defaults to `MOGWAI-001`. Every socket may name its own with
`/ws?account=`, and `GET /account?account=` reports whichever ledger it names,
so this selects a default rather than declaring the venue's one account. Set it
because the consumer asserts it: a nautilus host holds an account of its own
naming and compares it against what the venue reports, so a venue insisting on
its own label is a venue that host cannot use.

Who owes an account id is stated here as the usage contract it is, because the answer
differs by how you run the venue and the venue cannot tell which you meant.

- A shared venue - one `mogwai serve` whose address you hand to several consumers
  at once - requires every consumer to name its own account. This is on you, not
  on the venue: an id identifies a trader, and two consumers presenting one id are
  one trader as far as the venue can tell. It will hand the account to whichever
  connected most recently, which is the same mechanism that lets a dropped consumer
  reconnect to its own book. Leave them all on the default and they will take
  each other's ledger in turn.
- An ephemeral venue - spawned for one run, dying with the consumer that owns it -
  owes nothing. One connection has nobody to collide with, so naming an id would
  be ceremony. This is what the default exists for.

`/ws?callsign=` carries the identity a socket presents. A nautilus host dials
`/ws` twice, once for market data and once for execution, and both legs name the
same account by construction. Eviction keyed on the account id alone would make
the second dial disconnect the first. Sockets presenting the same callsign
coexist; a different one takes the ledger over and closes every incumbent
socket.

Absent means evict, on both sides. A socket that names no callsign has made no
claim to be the incumbent, so it displaces whoever is there and is displaced in
turn - which is exactly what every socket did before callsigns existed. Coexisting
is therefore opt-in, and the safe reading is what you get by saying nothing.

The venue reads nothing into the string beyond equality. What it needs is a value
stable across related sockets and their redials, and fresh in a restarted
process - `mogwai-adapter` mints one per process from the pid and the start
instant and puts it on both adapter objects, so a nautilus host configures nothing and
a restarted worker correctly reclaims its ledger from the sockets of the dead one.
Like the account id it is a bearer token: anyone who knows the pair joins that
ledger rather than displacing it, which is acceptable on a loopback venue and is
stated rather than assumed.

The contract also bounds what a misdial can cost. Distinct ids mean a consumer that
reaches the wrong venue - a recycled ephemeral port, say - presents an id that
venue has never seen and opens a fresh account there, rather than displacing
somebody's live connection. Shared ids on a shared venue are the case where a wrong
address becomes another run's problem instead of only your own.

The value must have the `ISSUER-NUMBER` shape, and boot is refused otherwise.
That is a nautilus rule rather than a wire rule - mogwai's own account type
accepts a bare word - but a nautilus `AccountId` cannot be constructed from one,
so a venue reporting `MOGWAI` boots cleanly, serves happily, and is rejected by
its consumer with an error naming neither this file nor this key. Refusing at
load costs a line.

## Account policies

A connecting consumer may name a risk policy, which the venue itself enforces. This is
a risk-policy layer, not a funded-account feature: a live venue has the same
machinery. A rule is a triple - what it measures, on what basis, and what it
does on breach - and two breach actions cover the known cases:
`lock_until_reset` flattens and refuses to open until the next reset,
`terminate` flattens and ends the account.

The policy is POSTed on `POST /accounts` as `policy` (inline knobs) or
`policy_preset` (a name). Resolution is total and three-step, like a symbol:
inline knobs win; otherwise a name registered under `[account_policies]` in
this file, or one this build ships, with registered shadowing shipped;
otherwise unpoliced. A name nobody has is an error rather than a silent fall
to unpoliced.

This build ships five illustrative shapes, not any firm's terms:

- `intraday-trail` - 2,000 trailing on peak equity, 1,000 daily lock
- `eod-trail` - 2,000 trailing on end-of-day balance, lock at 50,000
- `daily-limit-only` - 500 daily lock, no trail
- `static-drawdown` - 5,000 overall floor from opening equity that never
  ratchets, 2,500 daily lock
- `intraday-trail-sized` - the hard trail plus a 10-contract position cap

Register your own under `[account_policies.<name>]` with the same knobs a
consumer can POST: `currency` (required whenever any rule is set),
`trailing_drawdown` (`amount`, `basis` of `peak_equity` or `end_of_day_balance`,
optional `lock_at_equity`, `on_breach`), `daily_loss_limit` (`amount`,
`on_breach`), `overall_drawdown` (`amount`, `on_breach`), `max_position`
(`quantity`), and `reset_minute_utc` (default 1320, 22:00 UTC).

A registered programme may also carry
`[account_policies.<name>.opening_balances]`. When `POST /accounts` omits
`balances`, that table funds the new ledger; explicit request balances win.
The run-wide `[balances]` table still funds the default account.

A policed account opens only in its policy currency, whichever of the two
tables funds it. Equity is computed in that currency alone and the venue holds
no exchange rate, so funding a USD policy with USD and EUR together has no
honest reading: summing them at parity would anchor the account above any
equity it can ever observe, and its first mark would read as a loss of the
whole foreign leg and could liquidate it before it traded. The venue refuses
the configuration by name rather than converting or quietly dropping a leg. An
unpoliced account enforces nothing and values nothing, so it may hold any mix.

A daily-loss policy may bind only to a footprint containing its UTC reset
minute. The websocket upgrade refuses an absent boundary by name instead of
silently turning a daily limit into a run-lifetime limit. An always-open
instrument contains every reset minute.

`max_position` is refused at order entry rather than flattened after the fact.
It is the largest position the book can carry after this order, given worst-case
fill order of the working book: under netting, the worse extreme net; under
hedging, the larger of the two sides. Working orders count; reduce-only does
not, because a reduce-only leave cannot grow a side.

`GET /account` publishes the thresholds, remaining budgets, the position cap
and any breach for the evaluator, as `account.risk` in its body. A strategy that ended flat having spent most
of its budget is a different result from one that never came close.

## The instrument class

A config may carry no instrument-facing key at all, and many do: an unnamed
label selects a matching shipped preset or the NVDA default, and the derived
definition supplies the class, precision and increments. Write a
`[symbols.<SYM>]` table only for a label whose shape you want to differ from
that. Overlay keys are logged explicit choices:
they replace a knob the bundle sets, or add an optional section - `fees`,
`margin`, `calendar` - it leaves out. Top-level `base` and `quote` remain
invalid.

```toml
symbol = "BTCUSDT"

[symbols.BTCUSDT]
price_precision = 2
size_precision = 8
price_increment = "0.01"
size_increment = "0.00000001"

[symbols.BTCUSDT.class]
kind = "spot"
base = "BTC"
quote = "USDT"
```

`kind = "future"` takes `underlying`, `settlement_currency`, `multiplier` and
`asset_class` (`fx`, `equity`, `commodity`, `index`, `cryptocurrency`) instead.
A future is cash-settled and continuous: it has no base leg, no expiry and no
roll. Boot refuses a future whose `size_increment` is not exactly `1` or whose
`size_precision` is not `0` - a fractional contract has no meaning, and
nautilus hardcodes both on a `FuturesContract`. Tick value is not configurable:
it is `price_increment * multiplier`, so a config cannot contradict itself.
`[balances]` must fund the class's settlement currency, which is the quote for
spot and `settlement_currency` for a future.
Configured shapes and the default fallback are checked at boot. Every embedded
preset is also resolved then; a reachable preset whose currency is absent is
recorded as funding-barred and refused when a socket bind or a history request
selects it. The refusal names the symbol and the currency to add to
`[balances]`, and it arrives before any trading, so a runtime funds rejection
still means depletion and only depletion.

### Equity, and the conventions that go with it

`kind = "equity"` takes `currency` and an optional `multiplier` (one share per
contract, on every venue that lists shares). A share is a position and never a
currency balance: buying it debits the whole notional and credits shares, which
is what makes short sales, settlement periods and round lots expressible at all.

Three optional keys carry the conventions:

```toml
[symbols.AAPL.class]
kind = "equity"
currency = "USD"
lot_size = "100"          # orders must be a whole number of lots
borrowable = "50000"      # shares this account may be short; 0 is hard-to-borrow
settlement_ns = 172800000000000   # T+2, held unsettled for two days of sim time
```

`lot_size` (default `1`, meaning odd lots are accepted) governs what may be
submitted, and equally what a resting order may be amended to: a modify that
would put the order on an odd lot is refused exactly as the same submit would
be. It is deliberately not `size_increment`, which stays at one share:
a partial fill legitimately leaves an odd-lot remainder that the grid still has
to represent.

`borrowable` is the locate. Absent means the venue models no borrow constraint;
`0` states a name nobody will lend, and any other value caps how short the
account may go. It is checked against the account's net position in the symbol.

`settlement_ns` holds sale proceeds unspendable for that span. The money is
credited immediately - it is the account's - and appears as `locked` on the
balance row until it settles, which is what `T+N` means to a strategy. It is a
fixed sim span rather than N sessions, so a weekend does not stretch it; a
preset wanting the session-counted form owes a calendar-aware successor.

**Cash account or margin account.** An equity with no `[symbols.X.margin]` table
is a cash account: it pays the full notional on a buy and may not sell short at
any price, which is refused by name rather than as a funding shortfall. Give the
symbol a margin policy with `basis = "notional"` and it becomes a margin
account - `initial = "0.5"` and `maintenance = "0.25"` is Reg-T. It then posts a
fraction of the notional and borrows the rest, so the settlement balance goes
negative by the loan while the shares sit on the other side of it, and the
maintenance requirement is measured against the position's value at the mark.

## Margin, fees and the calendar

Every nested overlay form below is also legal under a symbol table: for
example, `[symbols.MNQ.margin]`, `[symbols.MNQ.fees.maker]`,
`[symbols.MNQ.calendar]`, `[symbols.MNQ.session]`, and
`[symbols.MNQ.override]`. The symbol-specific form applies after the matching
`[instrument.*]` default form.

`[instrument.margin]` is mandatory on a future and refused on a spot pair. It
takes `initial_per_contract`, `maintenance_per_contract` (positive, and no
greater than the initial - the reverse opens every position already in breach)
and `breach_action`, either `refuse` (the default: no new risk while equity is
below the maintenance requirement) or `liquidate` (the venue closes the
position through its own fill band). A future posts collateral rather than
holding notional at every funds site: submit, fill and amend alike.

`[instrument.fees.maker]` and `[instrument.fees.taker]` each take
`basis = "basis_points"` with a `rate` in `0 ..= 1000`, or
`basis = "per_contract"` with a non-negative `amount`. A negative rate refuses
boot; rebates are not modelled. Omitting the table is the fee-free venue.
Commission books in the settlement currency and reaches the consumer on the
fill.

`[instrument.calendar]` expresses genuine closure, which the hour and day
weights of `[instrument.session]` cannot: those shape intensity inside a session
that is already open, and must stay strictly positive. It takes `utc_offset_minutes`
(`-720 ..= 840`, fixed - DST is unmodelled), `open_windows` as sorted
non-overlapping half-open intervals in minutes from local Sunday 00:00 with at
most one wrapping past it, and an optional `settlement_minute_of_day` naming
the local minute the daily settlement price is struck. That minute must fall
inside an open window; a settlement cannot be struck on a shut market. While a
calendar reports closed, market orders and marketable limits are rejected with
`market closed`, resting orders persist and simply do not fill, and the mark
freezes at the last print before the close. No calendar table means always
open, which is the crypto case and the default.

## Presets

A requested symbol selects a committed preset of the same name, or NVDA when
unmatched - so `?symbol=MNQ` gets the index-future bundle from a config that
never mentions MNQ.
An explicit `preset = "MNQ"` in either overlay takes precedence and serves that
bundle under the requested symbol. A top-level overlay key replaces the knob
the bundle sets or adds an optional section it leaves out; a dotted path is
reached only through `[instrument.override]` or `[symbols.<SYM>.override]`,
which may not add a section and refuses boot on a path the bundle does not set.
The full rule, with its refusal messages, is stated once under "Overriding a
knob" in `docs/presets.md`. Each override is logged with both values. Every preset carries a `[provenance]` map with one
entry per knob it sets - `fitted`, `derived` or `declared` with a rationale -
and boot refuses a preset that leaves any knob undeclared. `mogwai presets`
lists them; `mogwai presets MNQ` prints one with its provenance.

Register another preset under `[instrument_presets.<name>]`, with the same
`instrument` and `provenance` tables printed by `mogwai presets <name>`. Names
are case-insensitive, a runtime registration shadows a shipped name, and an
inheritance parent may be either kind. Boot validates the full registry and
provenance before serving. This is the end of instrument intake: onboarding a
fitted instrument needs a config file and no method edit.

Perpetual funding is evaluated by the fill sweeper. A boundary crossed between
passes is charged exactly once on the first pass after it, using that pass's
mark, and the account snapshot carries the pass timestamp. Its maximum wall
delay is one `fill_sweep_interval_ms`; acceleration expands the corresponding
simulated span.

The replay and admission settings remain run-wide defaults. `fanout_depth` is
applied to each boat's own ring; the remaining settings are run-wide:
`exec_held_budget_bytes`, `admission_lane_frames`,
`pending_command_acts`, and `global_pending_command_acts`.

`zero_speed_stall_ms` is gone and a file still naming it is refused. It set how
long an unpaced tape parked waiting for its slowest subscriber to catch up, and
nothing does that any more: parking on ring occupancy let one slow passenger
pace a boat other accounts were sharing. A passenger that cannot keep up is now
told what it missed instead of waited for, so `fanout_depth` is the only knob
governing how much slack a passenger has before that happens.
`pending_command_acts` bounds one socket's sequential command queue;
`global_pending_command_acts` bounds queued or executing
commands across the run. A full bound produces a visible `AdmissionRejected`
without letting the engine see the command. There are no
account, tape-cap, subscription, or transport-profile configuration keys.

`AdmissionRejected` carries `retryable`, and it is the field to key on rather
than the reason text. Every refusal the venue issues today sets it `true`, and
that is the point: an admission refusal means the venue was full, not that it
said no, and stating that as data rather than as prose is what lets a consumer
act on it. A refusal that is genuinely not retryable would set it `false`, and
absent - a venue predating the field - decodes as `false`, so the safe reading is
what a consumer gets by not knowing.

The distinction survives the trip into a nautilus host, which is where it was
being lost. Nautilus's `OrderRejected` carries a reason string and a post-only
flag, and nothing else an adapter may set to say why, so a refused submit used
to reach a strategy looking exactly like "insufficient balance", terminal,
separable only by reading our wording.
`mogwai-adapter` now prefixes a retryable refusal's reason with its public
`RETRYABLE_REJECT_PREFIX` constant (`[retryable] `), leaving the venue's own
reason after it. A consumer matches the constant; nobody has to depend on a
sentence.

The built-in generator profile expresses cadence with
`mean_event_duration_s`, `children_mean`, `children_single_frac`, and
`levels_mean`. Raw-fill size is expressed as `latent_size_median` in the
instrument's native size unit. It is the continuous lognormal median before
minimum-size flooring, grid quantization, or round-lot snapping, so it must not
be read as the observed post-grid median. Explicit `top_sizes` values are
honored even with `uncalibrated` provenance; that provenance describes evidence,
not whether configuration is active. `trade_displacement_ticks` is only required
to be finite and non-negative; it is intentionally not capped at half
`quoted_width`, because the displayed BBO is one level and an aggressive parent
may print beyond the touch. The two quantities remain independent calibration
seams. The default `fanout_depth` is 1,048,576. At
boot, a custom value should exceed one wall second of baseline projected frames:
`children_mean / mean_event_duration_s * speed`.
An armed flow surge can exceed that baseline. Under the measured maximum surge,
the default holds only 0.114 wall seconds - longer than the 0.030 the previous
262,144 default held, but still far short of a wall second, so a surge-exposed
run should size this deliberately rather than inherit it.
`reference/performance.md` records the measurement under its protocol 8 section.

The fingerprint retains `mean_trade_notional` under its honest name for corpus
comparison; it is derived from the latent median, reference price, contract
multiplier, and lognormal shape and never feeds the sampler.

Websocket requests accept `?symbol=`, `?speed=`, `?duration_ms=`, and the paired
`?window_start_ns=` / `?window_end_ns=` named-window bounds. An absent
symbol binds the default river, which is what a consumer written before symbols
moved to the request does. An absent
speed uses the configured default. Speed is finite and non-negative, capped at
1,000,000, and quantized to micro-multiples, so `100` and `100.0000001` share.
A different quantized speed places a second boat on the same river. Two
sockets on one account cannot ride two cadences, of one river or of two: that
would give the ledger two clocks, and the second upgrade is a `400` naming a
river and speed the account is sitting on. The one-cadence rule belongs to the
account and holds for as long as any of its passengers is riding. Once the last
of them has gone the account may return at a new cadence. Duration is simulated milliseconds from
boarding and belongs to the passenger, not the boat, so passengers with
different durations share.

A named window is `[window_start_ns, window_end_ns)`. Both fields are required,
the span must be positive and inside the declared run, and `duration_ms` must be
absent. Its own warmup floor is `window_start_ns - warmup_ns`; a floor before
`TAPE_ORIGIN_NS` is refused at upgrade. Named placements never join another
account's cursor, even for identical bounds, while one account's data and
execution legs share because they present one callsign.

The window end is absolute, not a length from boarding: a leg joining a
placement its pair already opened waits only what is left to `window_end_ns`, so
both legs close at the window's end. The completion frame declares the full
`end - start` either way and reports `elapsed_ns` as the ride actually taken, so
a late leg reports less than it declared.

One ledger rides one placement, the same rule as one cadence and for the same
reason: a named window moves its boat's simulated epoch to the window's start.
An account already riding under one window start cannot open a socket on any
river under a different start, or under the run's shared origin, and is refused
with `a ledger rides one placement` in the 400 body. Windows sharing a start
and differing only in their end are one placement. The paired legs of one
adapter agree on their bounds by construction.

`MogwaiDataClientConfig` and `MogwaiExecClientConfig` expose the same choices as
`speed: Option<f64>`, `duration_ms: Option<u64>`, `window_start_ns`, and
`window_end_ns`; `with_window(start, end)` sets the paired form. Configure both legs alike;
the adapter appends present values to each websocket URL, and absent values keep
the venue defaults above.

Generator admission is based on mechanism constraints: positive finite values,
grid representability, coherent sweep probabilities, size units compatible with
the minimum tradable quantity, and volatility headroom below the GARCH cap.
The fingerprint's corpus ranges are diagnostics, not admission gates. An
operator configuration outside a fitted range logs a warning naming the corpus;
the committed preset test requires every shipped preset warning to be accepted
explicitly on the matching provenance entry using the
`accepted_diagnostics = ["outside-empirical-corpus-range"]` list. The test
compares the two sets exactly, so an unaccepted warning fails and a stale
acceptance fails after the warning disappears.
Whole-number products therefore use `price_decimals = 0` normally,
and a tick larger than Kraken's largest observed tick is not rejected merely
for being outside a crypto corpus.
