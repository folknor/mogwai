# Netting and hedging: the venue serves both

mogwai's own run config selects an order-management style with `oms_type`,
either `netting` (the default) or `hedging`. This is a **run-level** choice,
not an instrument one - it applies to the whole venue for the run, the same
way `seed` does, and every account the venue opens inherits it. (`speed` is not
a parallel: it is a default a `/ws` upgrade may override, and two speeds of one
river are two boats.)
One account is one ledger: a consumer trading several symbols books every fill on
all of them into its own account, and the style below decides only how positions
are keyed within it. Two accounts on one venue never share a position book.

- **Netting** collapses every fill on an instrument into one position per
  symbol: an opposing fill reduces or reverses that one position, and a
  consumer-supplied position id is echoed back on the wire but is not used to
  key anything.
- **Hedging** keeps opposing fills as separate positions, keyed by
  `position_id`. An order submitted with no id opens a fresh venue-assigned
  one; a fill reports the id the venue actually booked it against, which
  under hedging may not be the id the consumer sent.

Every price and quantity on the wire is a JSON string, always, in both directions:
`"quantity":"2"`, `"price":"100.25"`, never `"price":100.25`. A numeric
spelling is refused with a decode error rather than accepted, because a JSON
number goes through `f64` and a peer sending `12345678901234567890.123` would
otherwise get `12345678901234567000` booked as its price, silently and only on
the values wide enough to lose digits. An optional price spells "no value" two
ways - the field absent, or present and `null` - and both decode as absent.

The line is money, not "every decimal". String-only, everywhere it decodes:
the order, execution, account and market-data frames (submits, amends, order
updates and fills, `AccountState` with its balances, positions and margins,
order-status snapshots, trades and quotes); the `risk` block `GET /account`
publishes; and the opening balances in a `POST /accounts` body.

Still taking bare numbers, deliberately: `POST /control/divergence`, the
account policy inside a `POST /accounts` body, and the TOML run config. Those
are operator-supplied fractions and thresholds - a havoc probability, a
drawdown limit, an instrument multiplier - most of them spelled in TOML as
well as JSON, and none of them a quantity the venue books.

The order types the venue serves: Market, Limit, StopMarket, StopLimit,
TrailingStopMarket, TrailingStopLimit, MarketIfTouched, LimitIfTouched and
MarketToLimit. That is every order type nautilus expresses; none is refused.

A trailing stop ratchets off the tape's extremes, not off a sweep mark, and the
difference is worth stating because it is the one a consumer comparing against
a mark-based trail will meet first. The venue tracks the high and the low the
tape reached between two passes and ratchets on those, so a spike between
passes drags the trigger even though no pass ever observed that price as a
mark. The trail is therefore tighter than a mark-based one and can trigger
where a mark-based trail would not. This is deliberate - it is what a venue
watching every print does - but a shadow implementation trailing off marks will
diverge from it on exactly the spikes, and the divergence reads as a parity
mismatch rather than as an error.

A trailing order states exactly one of `trigger_price` and `activation_price`.
With a `trigger_price` the trail is armed the moment it is accepted, at the
trigger you stated. With an `activation_price` it rests unarmed - holding no
funds, counted by no exposure check - until a print touches the level toward
it (a sell trail activates when the tape rises to it, a buy trail when the
tape falls to it, the same direction a touched order enters from); the venue
then seeds the trigger `trail_offset` from the activating print, asks the
deferred funds question (a failing answer cancels the order there), and
reports the seeded trigger back on `OrderUpdated`. Stating both is refused as
contradictory, and stating neither is refused too: nautilus's
activate-at-first-print form is a shape this venue deliberately does not
serve, so say where trailing begins. An activation level the market is
already through activates on arrival.

Through the nautilus adapter, a trailing order stating both is read the way
nautilus reads it - dormant until activation - and reaches the wire as its
activation alone. Nautilus's risk engine denies a trailing order it cannot
price: one with no stated trigger is denied as having no market price unless the
host's cache holds the data its trigger type reads, and one that does is priced
from the cached trade or quote rather than from its activation level. So a host
states the trigger the trail will start from: activation less `trail_offset`
for a sell, plus it for a buy. The adapter drops a trigger at that level or
beyond it, where the venue's trail started from the activating print is exactly
what nautilus' would be. It refuses a trigger tighter than that level before
submitting, because nautilus would keep it as a floor and the wire cannot carry
one.

A `TrailingStopLimit` carries two offsets and no price. `trail_offset` is how
far its trigger sits from that extreme, as on a `TrailingStopMarket`. `limit_offset` is how far its limit sits from that
trigger, on the side the order can fill from - a sell rests at
`trigger - limit_offset`, a buy at `trigger + limit_offset`. The venue derives
the limit price from those and re-derives it every time the trigger ratchets and
every time you amend the trigger, so never send a `price`: it is refused at
submit and on a modify alike, because the first ratchet would overwrite it.
Amend the trigger and the venue reports the rederived limit back on
`OrderUpdated`.

Use it over `TrailingStopMarket` when you want a floor on the exit. Normally the
two behave alike, since a print that reaches the trigger is usually through the
limit as well. The difference shows when the tape gaps past both: the trailing
stop market takes whatever the gap offers, while the trailing stop limit rests
and waits rather than trading through your limit.

`post_only` - reject rather than take liquidity - is legal on `Limit`,
`StopLimit`, `LimitIfTouched` and `TrailingStopLimit`, and refused on every
other type. Those four are the ones whose purpose is to rest. It is refused on
`MarketToLimit` even though that type rests a remainder as a limit, because its
first act is to take what the touch offers, which is exactly what `post_only`
forbids. The refusal names the legal set rather than stating a rule, so a consumer
reading it does not have to infer which types it meant.

A `MarketToLimit` may carry any time in force, and the time in force
governs the remainder: `Fok` rejects the order before acceptance, `Ioc` cancels the
remainder, and `Gtc`, `Day` and `Gtd` keep it. The type's own doc argues it
exists because an IOC market cannot rest a remainder; that argues about why the
type exists, not about which time in force it may carry, so the combination is
admitted rather than refused.

A `MarketToLimit` takes the market and keeps the limit, which is both halves of
its name. Its first act walks the opposing quoted ladder exactly as a market
order does, except that its own stated price bounds the walk: a buy never fills
above its limit, a sell never below it. If the opposing touch is beyond the
limit, nothing is taken and the whole quantity rests. Marketability is judged
against that touch, without a band draw. Whatever is not taken rests as an
ordinary limit at the stated price and is swept, filled and expired like one,
subject to the time in force above.

That is a change of behaviour as of 2026-08-19, and it is stated rather than
quietly corrected because a consumer testing against the old venue saw the
mismatch: the fill used to take the whole quantity at the order's own stated
limit with no reference to the tape - a buy limited at 200 against a last print
of 100 filled at 200 - so no remainder arose on the clean path at all, and where
an armed `PartialFillNext` manufactured one, the kept remainder rested inert,
offered to no sweep, unable to fill or expire.

One carve-out, and it is a real difference: a `MarketToLimit` submitted as an
order-list child never takes the market. A held child is released by its
parent's fill, and a release rests the child at its stated price - the same
thing it does for every non-conditional type, because the release happens inside
the linkage pass with no market reading of its own to price against. So a
market-to-limit exit leg is, in practice, a limit exit leg. That is stated here
rather than corrected because the alternative - handing the release a reading so
a released child can execute on arrival - is a change to what an order-list
child means, and `validate_order_link` refuses a `Market` child on exactly the
argument that a released child rests.

Order lists are served, so a genuine bracket needs no workaround. See
[Order lists](order-lists.md) for the rules and what each one does.

Time in force: Gtc, Ioc, Fok, Day and Gtd. A conditional may be Day or Gtd but
never Ioc or Fok - an order that must fill immediately cannot also wait for a
trigger. `Gtd` carries an `expire_time`; `Day` does not, because its expiry is
the instrument's own session close rather than anything a consumer states, and an
instrument with no calendar never expires one.

An expired order reports `OrderExpired`, not `OrderCanceled`, and its terminal
status on an order query is `Expired`. Match on it: an order you cancelled and
an order whose stated lifetime ran out are different outcomes, and a consumer that
folds both into "cancelled" cannot tell a venue action from its own time in
force. A nautilus host sees the distinction as `OrderStatus::Expired` and an
`OrderExpired` event.

A hedging reduce-only order must name the `position_id` it reduces. Without
one, "reduce whatever I have" is ambiguous when several independent or
opposing positions exist, so the venue rejects the submit instead of assigning
a fresh position id that cannot refer to an existing position.

A hedging order may supply any `position_id` of its own, with one exception:
it may not claim an id the venue has yet to mint. Venue-assigned ids take the
form `VP-<n>-<namespace>`, at most 37 bytes and so always within the 64-byte
`position_id` cap; the sequence is shared by every symbol on the ledger, so
the id names no symbol. A supplied id in that form, under the ledger's own
namespace, for a sequence the ledger has not reached, is rejected on any
symbol with "position_id is in the venue-minted form for a sequence not yet
minted". Without that, the venue's later anonymous order minting the same id
would book into the consumer's position. Echoing back an id the venue has
already assigned - which is how a reduce-only order names its position - is
always allowed. So is supplying an already-assigned id on a different symbol:
the venue keeps the two rows apart by symbol, but a nautilus host keys a
position by its id alone and would see one position, so reusing an id across
symbols is the consumer's choice to avoid.

The prefix is `VP-` rather than `P-` because nautilus treats a `PositionId`
beginning `P-` as a virtual position and books a hedging flip onto a freshly
generated id. The venue's own reduce-only closes mint client order ids of the
same shape, `LQ-<n>-<namespace>` for a margin liquidation and
`RISK-<n>-<namespace>` for an account-policy flatten.

Set it in your run config:

```toml
oms_type = "hedging"
```

`/health` reports the run's active `oms_type`, so a consumer connecting to a
venue it did not configure itself can confirm which mode it landed on before
trading.

## The venue does not gate on your consumer's configuration

On the nautilus side, `MogwaiExecClientConfig` carries its own `oms_type`
(matching your strategy's OMS style) and its own `account_type` (defaulting
to `Cash`). **mogwai never refuses a connection over either of these.** A
consumer configured for hedging can trade against a netting-mode run and vice
versa; a consumer configured with a cash account can trade a futures instrument
that posts margin. The venue is authoritative for its own book regardless of
what the connecting consumer declares about itself.

That permissiveness has real consequences worth knowing about rather than
discovering, all on your side of the wire. A consumer left on the default
`account_type = "cash"` while trading a futures instrument meets three:

- nautilus' `CashAccount` has no storage for margin balances, so the venue's
  reported margin rows are dropped on your side;
- nautilus values a cash account's open positions at their full notional, so
  your equity reads the whole contract value on top of a balance that never
  paid it;
- a cash account refuses any state with a negative balance, so a loss that
  takes the venue's balance below zero leaves your account frozen at its last
  accepted state.

The venue still posts and reports correctly - `/account`, the account snapshot
on the wire, and the adapter's forwarded balance and `MarginBalance` rows are
all right - the consumer's account type simply reads them wrongly. If you are
trading futures instruments, configure `account_type = "margin"` on the exec
client. The reverse mismatch also misreads: an equity held under a margin
account is valued at its cash after purchase plus only its unrealized PnL,
understating it by the whole cost basis. `reference/nautilus.md` rule 1 has
the mechanism. mogwai will not choose for you and will not refuse you if you
choose wrongly.

A cash or margin account comes through a node's startup as the venue
reported it: the portfolio's startup initializers leave a venue-reported
account of either type alone, so a strategy's `on_start` reads venue truth.
A wallet or betting account is recomputed by nautilus at startup instead.
`reference/nautilus.md`, in its money section, has the mechanism.
