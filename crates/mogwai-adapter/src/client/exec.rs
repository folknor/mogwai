// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! `MogwaiExecutionClient`: the `ExecutionClient` half of the adapter. Owns
//! the order/fill/position mirror (`ExecState`), the websocket order
//! dispatch, the venue-message-to-nautilus-event translation, and the
//! report generators startup reconciliation consumes. Plumbing shared with
//! the data half (the havoc dispatch pipeline, the instrument cache,
//! clock/url glue) lives in `super::shared`.

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, ensure};
use async_trait::async_trait;
use mogwai_protocol::{
    Command, FillSnapshot, HavocSpec, InstrumentDef, OrderStatusInfo, OrderStatusSnapshot,
    SimClock, Symbol, VenueMessage,
};
use nautilus_common::{
    clients::ExecutionClient,
    live::{get_runtime, sender::EventSender, try_get_exec_event_sender},
    messages::ExecutionEvent,
    messages::execution::{
        BatchCancelOrders, CancelOrder, GenerateFillReports, GenerateOrderStatusReport,
        GenerateOrderStatusReports, GeneratePositionStatusReports, ModifyOrder, QueryOrder,
        SubmitOrder,
    },
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter};
use nautilus_model::{
    accounts::AccountAny,
    enums::{LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TriggerType},
    events::{
        AccountState as NautilusAccountState, OrderAccepted, OrderCancelRejected, OrderCanceled,
        OrderDeniedReason, OrderEventAny, OrderExpired, OrderFilled, OrderModifyRejected,
        OrderRejected, OrderSubmitted, OrderTriggered, OrderUpdated,
        account::state::BALANCES_SNAPSHOT_COMPLETE_INFO_KEY,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, TradeId, Venue, VenueOrderId,
    },
    orders::Order,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Money, currency::Currency},
};
use nautilus_network::http::HttpClient;
use rust_decimal::Decimal;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use crate::{
    MOGWAI_VENUE, MogwaiExecClientConfig,
    client::shared::{
        HavocDelivery, HavocFilter, abort_tasks, conn_havoc, enqueue_havoc,
        fetch_clock_or_identity, flush_havoc_into_pump, inbound_havoc, instrument_def, join_url,
        lock_recover, now_unix_nanos, request_timeout_secs, run_identity_check,
        schedule_reorder_flush, seed_instruments, spawn_latency_pump, symbol_from_instrument,
        track_task, wait_connected,
    },
    convert,
    lifecycle::{DialLedger, HttpQuota, WsConnectionConfig, run_ws_connection},
};

const ACCOUNT_REGISTRATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const ACCOUNT_REGISTRATION_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Pull the configured account's ledger from `GET /account`.
///
/// The account is always named, for the reason `ws_url` names it on the socket:
/// the venue resolves accounts totally, so a pull naming none is answered from
/// the run's default ledger whatever the host's config said, and nothing in the
/// answer says which ledger it describes. Naming it makes the configured id the
/// ledger this pull actually reads. The key must be spelled exactly `account`;
/// the venue's query carrier denies unknown fields, so a misspelling is a 400
/// rather than a quietly defaulted snapshot.
///
/// The query is written by the venue's own carrier,
/// `mogwai_protocol::http::AccountQuery`, so the key cannot be misspelled here
/// and the id is form-encoded the way the venue's decoder reads it.
///
/// Every failure is one kind. A 404 once meant a venue predating the route and
/// was let through with the account left to seed off the first fill; the venue
/// and this client build from one tree and the route always answers, so a 404
/// now means the address is not this venue, and it fails like any other.
async fn fetch_account(
    http: &HttpClient,
    quota: &HttpQuota,
    base: &str,
    account_id: AccountId,
) -> anyhow::Result<mogwai_protocol::AccountState> {
    quota.wait().await;
    let query = mogwai_protocol::http::AccountQuery {
        account: Some(account_id.as_ref().to_owned()),
    };
    let url = format!(
        "{path}?{query}",
        path = join_url(
            base,
            mogwai_protocol::routes::segment(mogwai_protocol::routes::ACCOUNT),
        ),
        query = query.to_query()
    );
    let response = http
        .get(
            url,
            None,
            None,
            Some(mogwai_protocol::DEFAULT_REQUEST_TIMEOUT_SECS),
            None,
        )
        .await
        .context("fetch account")?;
    anyhow::ensure!(
        response.status.is_success(),
        "fetch account returned {}",
        response.status.as_u16()
    );
    // The venue's own body type, strict at the snapshot and the nested account,
    // so a key either side moves is a decode failure here rather than a list of
    // names this client keeps by hand. `sweep_passes` is evaluator observation
    // this client has no reader for; decoding it is still what keeps the body
    // exact.
    serde_json::from_slice::<mogwai_protocol::http::AccountSnapshot>(&response.body)
        .map(|snapshot| snapshot.account)
        .context("decode account")
}

/// Notes the venue's account label when it differs from the configured one.
///
/// This was once a fatal equality check, and killing it is the point. Under an
/// earlier slot model a client named a slot and the venue honoured it, so a
/// snapshot bearing another id meant the venue had routed someone else's
/// account here and adopting it would have corrupted this one. The check was
/// removed when the venue collapsed to a single ledger; the venue has since
/// become per-account again (one ledger per account id, `GET /account` naming
/// whose with `?account=`), and [`fetch_account`] names the configured account
/// on every pull, so the venue answers for exactly the ledger this client is
/// configured to trade. The label the answer carries is therefore cosmetic:
/// which ledger was read is settled by the query, not by the id printed in the
/// snapshot, and the configured id stays authoritative for everything this
/// adapter emits.
///
/// It also could not be satisfied. The venue reported a bare `MOGWAI` for one
/// release - legal as a `mogwai_protocol::AccountId`, and unconstructable as a
/// nautilus one, which parses `ISSUER-NUMBER` - so no configured value could
/// equal it and every run died on connect. That specific id is fixed venue-side,
/// but a check that can deadlock a run over a label is worth removing on its own
/// terms rather than repairing.
///
/// Differing is still worth saying once, at connect: it means the venue config
/// and the client config name the account differently, which is confusing when
/// reading two logs side by side even though nothing downstream depends on it.
fn note_account_label(state: &mogwai_protocol::AccountState, configured: AccountId) {
    if state.account_id.as_str() != configured.as_ref() {
        tracing::info!(
            venue_account = %state.account_id.as_str(),
            configured_account = %configured,
            "the venue labels its ledger differently from this client; using the configured id"
        );
    }
}
/// Posts every arm in `spec.venue` to the venue's control plane, once, at
/// connect.
///
/// The account scope is per arm rather than blanket, because water-side and
/// terminal arms do not belong to a ledger. `arm_divergence` passes the
/// request's account through to `Run::arm` for every account-side arm.
/// `DelayAcks`, `CommandLatency`, `GoDark` and `StallData` blur one account's
/// view, so on a shared venue an unscoped one blacks out the whole batch rather
/// than this strategy. Engine arms and `FeeSurcharge` act on that account's
/// ledger, and `FaultTape`
/// refuses an account outright with a `400`, since there is no venue left to
/// scope. `CancelOpenOrderSilently` is the one scoped arm this carrier cannot
/// deliver at all; `validate_havoc` refuses it at config time, so nothing here
/// has to decide what to do with it.
async fn ship_venue_havoc(
    http: &HttpClient,
    http_base: &str,
    spec: &HavocSpec,
    account_id: AccountId,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let url = join_url(
        http_base,
        mogwai_protocol::routes::segment(mogwai_protocol::routes::CONTROL_DIVERGENCE),
    );
    for divergence in &spec.venue {
        // Scoped by the venue's own predicate, which is exhaustive over the
        // kinds, so the next variant somebody adds is decided there once rather
        // than here and in the venue separately.
        let account = divergence
            .accepts_account_scope()
            .then(|| account_id.to_string());
        let request = mogwai_protocol::http::DivergenceRequest::new(divergence, account);
        let body = serde_json::to_vec(&request).context("encode divergence request")?;
        let mut headers = HashMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        let response = http
            .post(
                url.clone(),
                None,
                Some(headers),
                Some(body),
                Some(timeout_secs),
                None,
            )
            .await
            .context("post divergence")?;
        ensure!(
            response.status.is_success(),
            "post divergence returned {}",
            response.status.as_u16()
        );
    }
    Ok(())
}
#[derive(Debug)]
pub struct MogwaiExecutionClient {
    /// This client's claim on its host's account row. Declared first so it is
    /// released before `core`, whose `Rc` is what keeps the cache's address
    /// from being reused while the claim names it; `Drop` has fenced the
    /// tasks before any field goes.
    _row: RowClaim,
    core: ExecutionClientCore,
    config: MogwaiExecClientConfig,
    emitter: ExecutionEventEmitter,
    connected: Arc<AtomicBool>,
    connected_notify: Arc<tokio::sync::Notify>,
    http: HttpClient,
    http_quota: HttpQuota,
    sim: SimClock,
    ws_cmd: Option<UnboundedSender<ExecWsCommand>>,
    state: Arc<Mutex<ExecState>>,
    instruments: Arc<Mutex<HashMap<Symbol, InstrumentDef>>>,
    /// In-flight `QueryOrders`/`QueryFills` waiters keyed by correlation id.
    /// The WS reader (via `handle_exec_message`) resolves each waiter when
    /// the venue's snapshot reply lands; `stop()` drains the maps so a waiter
    /// blocked on a dead socket errors out instead of waiting out its timeout.
    pending: Arc<Mutex<PendingQueries>>,
    /// Handles for this client's spawned tasks: the WS reader, the havoc
    /// latency pump, and every `query_order` probe. Shared behind an
    /// `Arc<Mutex<..>>` so the `&self` handlers can record a task alongside the
    /// `&mut self` connect path; `stop()` aborts the lot so a task that
    /// outlived the client cannot emit exec events (its emitter still holds a
    /// live sender clone) after the client stopped.
    task_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// A clone of the sender installed on the emitter, kept solely to ask
    /// whether the nautilus runner still holds the receiving end.
    ///
    /// The emitter answers "is a sender installed", never "is the receiver
    /// alive", and `send_order_event` swallows the difference into a
    /// `log::warn!`. A retained sender answers the second question through
    /// `is_closed()`, which is the only one the terminal policy needs: sink
    /// loss is the terminal fact, not whether one particular enqueue succeeded.
    ///
    /// Client-scoped and replaceable rather than copied into each generation,
    /// mirroring the emitter's own slot. A plain clone captured by a transport
    /// task would freeze the old sender across a later `start()`, keeping the
    /// old runner's channel open after the emitter had stopped retaining it -
    /// the emitter's shared slot makes replacement visible everywhere, and the
    /// witness has to track it or it stops being a witness for the sink the
    /// emitter actually uses. A mutex rather than the emitter's `ArcSwapOption`
    /// because the critical section is a `is_closed()` read with no await in
    /// it, and that does not earn a dependency this workspace does not have.
    ///
    /// This does not extend the channel's life beyond what the emitter already
    /// does: `set_sender` stores and never clears, so a started client already
    /// pins its exec sender for as long as it lives. The runner's `recv` ends
    /// only when every one of its channels closes, so a witness outliving the
    /// emitter retention would convert a clean shutdown into a hang. This one
    /// shares the emitter's ownership graph exactly.
    sink: Arc<Mutex<Option<EventSender<ExecutionEvent>>>>,
    /// The transport generation currently entitled to emit; `NO_GENERATION`
    /// when none is.
    ///
    /// Every emission is guarded by it. Without that guard the emitter's shared
    /// sender slot becomes a cross-generation bug: a task left over from a
    /// retired connection would observe whatever sender a later `start()`
    /// installed and emit into it, attributing a dead generation's events to a
    /// live one. Retirement clears this before it asks for task cancellation,
    /// because cancellation is asynchronous and a late task must refuse on its
    /// own rather than be raced to a stop.
    generation: Arc<AtomicU64>,
    /// Issues generation ids. Only `connect()` reads it, and it holds `&mut
    /// self`, so a plain counter is enough.
    next_generation: u64,
    /// Raised when a generation observes its sink closed, and read by the WS
    /// reader, which owns reconnect policy and is the only thing that can stop
    /// redialling.
    sink_dead: Arc<AtomicBool>,
}

/// One execution client's exclusive claim on a host's account row: the cache
/// it writes into, by address, and the account id its events carry.
///
/// Each client orders the account states it emits against its own dial and
/// its own frontiers, and command output reaches only the socket that issued
/// it, so two mogwai clients writing one row - one host, two execution
/// clients, one account id - would interleave captures neither could order.
/// No shared admission is worth building for a topology nothing ships, so the
/// second client is refused at construction instead, loudly.
///
/// The address is a sound identity while the claim is held: the claimant's
/// `ExecutionClientCore` holds the cache's `Rc` for its whole life, so the
/// allocation cannot be freed and reused under a live claim. What the claim
/// does not cover: events a dropped predecessor had already enqueued, which
/// the runner may apply after a successor's `connect` has read the cache, and
/// any producer that is not a mogwai execution client.
#[derive(Debug)]
struct RowClaim {
    key: (usize, String),
}

static CLAIMED_ROWS: std::sync::LazyLock<Mutex<std::collections::HashSet<(usize, String)>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

impl RowClaim {
    fn take(cache: &nautilus_common::cache::Cache, account_id: AccountId) -> anyhow::Result<Self> {
        let key = (
            std::ptr::from_ref(cache) as usize,
            account_id.as_str().to_owned(),
        );
        let fresh = lock_recover(&CLAIMED_ROWS, "claimed account rows").insert(key.clone());
        ensure!(
            fresh,
            "another mogwai execution client already writes account {account_id} into this host's \
             cache; two clients on one account row cannot order their account states against \
             each other"
        );
        Ok(Self { key })
    }
}

impl Drop for RowClaim {
    fn drop(&mut self) {
        lock_recover(&CLAIMED_ROWS, "claimed account rows").remove(&self.key);
    }
}

impl Drop for MogwaiExecutionClient {
    /// Fences the writer before the claim goes. The reader and pump are
    /// spawned tasks holding clones of the emitter, so dropping the client
    /// alone would leave them able to enqueue into the row after a successor
    /// took it. Retiring the generation under the exec-state guard is what
    /// makes a late task refuse on its own, as `stop` does; then the aborts.
    fn drop(&mut self) {
        {
            let _guard = lock_recover(&self.state, "exec state");
            self.generation.store(NO_GENERATION, Ordering::Release);
        }
        abort_tasks(&self.task_handles);
    }
}

/// The generation value meaning "no transport generation may emit".
///
/// Zero is never issued: `next_generation` starts at 1, so a context can never
/// hold this by accident.
const NO_GENERATION: u64 = 0;

impl MogwaiExecutionClient {
    /// Creates a new disconnected mogwai execution client.
    ///
    /// # Errors
    ///
    /// Returns an error if the supplied config is invalid.
    pub fn new(core: ExecutionClientCore, config: MogwaiExecClientConfig) -> anyhow::Result<Self> {
        config.validate()?;
        // The trader identity comes off the core, never off the config. Since
        // nautilus 0.63 the node passes the trader id to the factory, so the
        // core is the one authority for it; a config field beside it would be a
        // second, unvalidated source that could stamp emitted events with an
        // identity the client is not registered under.
        let emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            core.trader_id,
            config.account_id,
            config.account_type,
            None,
        );
        let http = HttpClient::builder()
            .timeout_secs(mogwai_protocol::DEFAULT_REQUEST_TIMEOUT_SECS)
            .build()
            .context("create HTTP client")?;
        let row = RowClaim::take(&core.cache(), core.account_id)?;
        Ok(Self {
            core,
            http_quota: HttpQuota::from_conn(&conn_havoc(&config.havoc), SimClock::identity()),
            config,
            emitter,
            connected: Arc::new(AtomicBool::new(false)),
            connected_notify: Arc::new(tokio::sync::Notify::new()),
            http,
            sim: SimClock::identity(),
            ws_cmd: None,
            state: Arc::new(Mutex::new(ExecState::default())),
            instruments: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(PendingQueries::default())),
            task_handles: Arc::new(Mutex::new(Vec::new())),
            sink: Arc::new(Mutex::new(None)),
            generation: Arc::new(AtomicU64::new(NO_GENERATION)),
            next_generation: NO_GENERATION,
            sink_dead: Arc::new(AtomicBool::new(false)),
            _row: row,
        })
    }

    /// Points this client's emitter and its sink witness at one channel.
    ///
    /// The only place either is installed. Keeping it to one helper is the
    /// whole guarantee available here: nothing in the nautilus API can prove
    /// that a given emitter and a given retained sender name the same channel,
    /// so the guarantee has to come from their never being set apart.
    ///
    /// Replacement is deliberate rather than first-write-wins. A runner rebinds
    /// the thread-local to reclaim it from a previous runner, so a client that
    /// is handed a newer sender must move to it; refusing would pin it to a
    /// runner that may already be gone.
    pub(crate) fn install_sink(&mut self, sender: EventSender<ExecutionEvent>) {
        *lock_recover(&self.sink, "exec sink witness") = Some(sender.clone());
        self.emitter.set_sender(sender);
    }

    /// Retires the current transport generation's connectivity flag by
    /// replacing the shared cell outright, not by storing `false` into it.
    ///
    /// `abort_tasks` is not synchronous: cancellation is delivered at the
    /// aborted task's next await point, so a reader caught between
    /// `connect_async(..).await` returning and its first select can still run
    /// `connected.store(true)` after the caller has stored `false`. That
    /// leaves a stopped client reporting itself connected, and a subsequent
    /// `wait_connected` returning success for a socket that never opened.
    /// Swapping the `Arc` means the retired reader writes to a cell nobody
    /// reads: the drop timing of the old generation stops being a
    /// correctness property.
    fn retire_connected_flag(&mut self) {
        self.connected = Arc::new(AtomicBool::new(false));
        self.connected_notify = Arc::new(tokio::sync::Notify::new());
    }

    /// The status this client's reconciliation mirror currently holds for one
    /// order, or `None` if the mirror does not know it.
    ///
    /// Read-only, and deliberately the mirror rather than venue truth: the
    /// mirror is the adapter's own belief about an order, and a class of defect
    /// exists that is invisible from every other surface - an amend ack that
    /// recomputes status from fill progress alone walks a `Triggered` conditional
    /// back to `Accepted`, desyncing the mirror from the engine for the rest of
    /// the run without changing a single emitted event. Nautilus' own FSM keeps
    /// `(Triggered, Updated) => Triggered`. Exposed so that invariant can be
    /// gated; it is never a control surface.
    #[must_use]
    pub fn mirrored_order_status(&self, client_order_id: ClientOrderId) -> Option<OrderStatus> {
        order_record(&self.state, client_order_id).map(|record| record.status)
    }

    #[cfg(all(test, any()))]
    fn is_started(&self) -> bool {
        self.core.is_started()
    }

    #[cfg(all(test, any()))]
    fn is_stopped(&self) -> bool {
        self.core.is_stopped()
    }

    fn send_ws(&self, cmd: &ExecWsCommand) -> anyhow::Result<()> {
        let tx = self
            .ws_cmd
            .as_ref()
            .context("mogwai execution client is not connected")?;
        tx.send(cmd.clone())
            .context("send execution websocket command")
    }

    /// One nautilus `OrderInitialized` as this venue's wire submit, linkage and
    /// all. Shared by the single-order and order-list paths so the two cannot
    /// disagree about what a leg means.
    ///
    /// A host-stated price on a `Market` order is never dropped here, and never
    /// left for the socket to discover either. `MarketOrder`'s own constructors
    /// cannot produce one - `MarketOrder::from(OrderInitialized)` asserts the
    /// price is absent - but that is not the event this method receives:
    /// `SubmitOrder::new` takes an arbitrary `OrderInitialized`, every field of
    /// which is `pub`, so `order_type = Market` beside `price = Some(..)` is
    /// reachable through nautilus's public API with nothing to stop it. Dropping
    /// the price would hide that; forwarding it alone would make the refusal
    /// depend on a live socket and arrive as a venue rejection for an event the
    /// adapter could already see was malformed.
    ///
    /// So the built frame is run through `validate_submit_order` at
    /// `SubmitPhase::PreStamp` before it leaves - the venue's own decode-boundary
    /// verdict (`mogwai_venue::http::boundary_error` calls the same function at
    /// the same phase), not a second copy of its rule table that could drift from
    /// it. A malformed init therefore fails conversion, which by the convert-first ordering
    /// above returns before any event is emitted or any mirror record exists, and
    /// nautilus denies the order with the venue's own reason on it.
    ///
    /// The `TrailingStopLimit` exception below is different in kind: nautilus has
    /// a stated limit field that mogwai deliberately represents as an offset, so
    /// dropping it is a representation change rather than a discarded refusal.
    fn wire_submit(
        &self,
        client_order_id: &ClientOrderId,
        instrument_id: InstrumentId,
        position_id: Option<PositionId>,
        init: &nautilus_model::events::OrderInitialized,
    ) -> anyhow::Result<mogwai_protocol::SubmitOrder> {
        self.refuse_unrepresentable_quote_quantity(client_order_id, instrument_id, init)?;
        convert::wire_trigger_type(init.trigger_type)?;
        if init
            .trigger_instrument_id
            .is_some_and(|id| id != instrument_id)
        {
            anyhow::bail!(
                "cross-instrument triggers are unsupported: MOGWAI triggers from the order instrument's tape"
            );
        }
        // Nautilus states a trailing offset with a type beside it - price,
        // ticks, basis points. Only the price form maps: the venue's trail
        // is an absolute distance, and converting the others needs a
        // reference price the two ends would have to agree on separately.
        let trail_offset =
            convert::wire_trail_offset(init.trailing_offset, init.trailing_offset_type)?;
        let wire = mogwai_protocol::SubmitOrder {
            client_order_id: client_order_id.to_string(),
            symbol: symbol_from_instrument(instrument_id),
            position_id: position_id.map(|id| id.to_string()),
            side: convert::wire_side(init.order_side),
            order_type: convert::wire_order_type(init.order_type)?,
            quantity: init.quantity.as_decimal(),
            price: match init.order_type {
                OrderType::TrailingStopLimit => None,
                _ => init.price.map(|p| p.as_decimal()),
            },
            // A dormant trailing order's stated trigger is dropped onto the
            // wire's activation-only form, or refused where it is tighter than
            // the trail's first level; see `wire_trigger_price`.
            trigger_price: convert::wire_trigger_price(
                init.order_type,
                init.order_side,
                init.trigger_price.map(|p| p.as_decimal()),
                init.activation_price.map(|p| p.as_decimal()),
                trail_offset,
            )?,
            trail_offset,
            // The limit half of a trailing stop limit, under the same
            // offset-type restriction and for the same reason. The venue
            // derives the limit price from it, so a nautilus-stated `price` on
            // this type is dropped rather than forwarded - the wire refuses one
            // there, and forwarding it would trade a working order for a
            // rejection over a field the first ratchet would have overwritten.
            limit_offset: match init.order_type {
                OrderType::TrailingStopLimit => {
                    convert::wire_trail_offset(init.limit_offset, init.trailing_offset_type)?
                }
                _ => None,
            },
            // Where trailing begins. Forwarded as stated. A nautilus trailing
            // order stating both this and a trigger is dormant, and reaches
            // the wire as this alone - the trigger mapping above. One stating
            // neither (nautilus's activate-at-first-print form, which this
            // venue deliberately does not serve) is refused by the wire's
            // own validator below, with the venue's reason, rather than
            // silently reshaped.
            activation_price: init.activation_price.map(|p| p.as_decimal()),
            reduce_only: init.reduce_only,
            post_only: init.post_only,
            time_in_force: convert::wire_time_in_force(init.time_in_force)?,
            expire_time: init.expire_time.map(|ts| ts.as_u64()),
            link: convert::wire_order_link(init)?,
        };
        if let Err(reason) =
            mogwai_protocol::validate_submit_order(&wire, mogwai_protocol::SubmitPhase::PreStamp)
        {
            anyhow::bail!(
                "this OrderInitialized is malformed for MOGWAI: {reason}. Fix the event the \
                 strategy submitted; the venue refuses this frame at its decode boundary"
            );
        }
        Ok(wire)
    }

    /// Refuses a quote-denominated quantity the wire cannot carry.
    ///
    /// The wire `quantity` is in base units - contracts for an inverse - and
    /// has no denomination flag, while nautilus hands `OrderInitialized.quantity`
    /// through to `submit_order` untouched whatever `quote_quantity` says: the
    /// risk engine converts a quote quantity only for its own checks, and only
    /// the simulated matching engine ever rewrites the order. Forwarding the
    /// number would size a 10,000 USDT buy as 10,000 base units.
    ///
    /// An inverse is the exception, because there nautilus itself reads the
    /// flagged quantity as the contract quantity: the risk engine's
    /// `order_risk_quantity` and the matching engine's resize both leave it
    /// unconverted, so forwarding it is exact. Forwarded orders keep the flag
    /// on every later `OrderUpdated` (see `OrderRecord::quote_quantity`). The
    /// risk engine skips its min/max quantity bounds for any flagged order,
    /// inverse included, and the venue has no such bounds of its own; that
    /// skip is nautilus policy, the same in its sandbox, and is deliberately
    /// not re-imposed here. The inverse test reads nautilus's cache - the
    /// definition the risk engine judged the order against - and an instrument
    /// absent from it proves no exception, so the order is refused.
    ///
    /// Raised as `OrderDeniedReason::UnsupportedQuoteQuantity` through the
    /// ordinary conversion error, so the engine denies it as
    /// `SUBMIT_FAILED: UNSUPPORTED_QUOTE_QUANTITY: ..` before any event or
    /// mirror record exists, and a refused flagged leg aborts its whole list.
    fn refuse_unrepresentable_quote_quantity(
        &self,
        client_order_id: &ClientOrderId,
        instrument_id: InstrumentId,
        init: &nautilus_model::events::OrderInitialized,
    ) -> anyhow::Result<()> {
        if !init.quote_quantity {
            return Ok(());
        }
        let inverse = self
            .core
            .cache()
            .instrument(&instrument_id)
            .map(nautilus_model::instruments::Instrument::is_inverse);
        let detail = match inverse {
            Some(true) => return Ok(()),
            Some(false) => format!(
                "MOGWAI sizes a non-inverse instrument in base units; order {client_order_id} on \
                 {instrument_id} has quote_quantity=true, and forwarding its quantity would read \
                 quote units as base units. Supply a base-unit quantity and set \
                 quote_quantity=false"
            ),
            None => format!(
                "cannot establish quantity semantics for order {client_order_id}: instrument \
                 {instrument_id} is absent from the nautilus cache, and a quote-flagged quantity \
                 is forwarded only for a confirmed inverse. Populate the instrument cache, or \
                 supply a base-unit quantity and set quote_quantity=false"
            ),
        };
        Err(anyhow::Error::new(
            OrderDeniedReason::unsupported_quote_quantity_with_detail(detail),
        ))
    }

    /// Mirror the order locally and tell nautilus it is on its way.
    ///
    /// Emitted only once conversion has succeeded and the mirror record exists.
    /// The dispatch that follows may still fail at transport (the WS command
    /// channel is gone), in which case `dispatch_order` synthesizes the
    /// matching `OrderRejected` - a valid Submitted -> Rejected transition - so
    /// the order still reaches a terminal state.
    fn announce_submitted(
        &self,
        client_order_id: &ClientOrderId,
        strategy_id: nautilus_model::identifiers::StrategyId,
        instrument_id: InstrumentId,
        init: &nautilus_model::events::OrderInitialized,
        ts_command: UnixNanos,
    ) -> anyhow::Result<()> {
        let submitted = self.build_submitted(client_order_id)?;
        self.commit_submitted(
            submitted,
            client_order_id,
            strategy_id,
            instrument_id,
            init,
            ts_command,
        );
        Ok(())
    }

    /// The fallible half of an announcement: resolve the cached order and build
    /// its `OrderSubmitted`. Nothing here is observable, which is what lets a
    /// multi-leg submission resolve every leg before any leg is announced.
    fn build_submitted(&self, client_order_id: &ClientOrderId) -> anyhow::Result<OrderSubmitted> {
        let order = self.core.get_order(client_order_id)?;
        let ts_init = now_unix_nanos(self.sim);
        Ok(OrderSubmitted::new(
            self.core.trader_id,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            self.core.account_id,
            UUID4::new(),
            ts_init,
            ts_init,
        ))
    }

    /// The infallible half: insert the mirror record and emit the event. It
    /// takes no `Result` on purpose - once the first leg of a list has been
    /// announced there is no honest way to fail the second, so the mutex is
    /// taken through `lock_recover` (poison-recovering, as everywhere else in
    /// this client) rather than through a `?`.
    ///
    /// This applies to both callers, and the single-order path inherits a
    /// behavior change: `announce_submitted` used to return `Err("execution state mutex
    /// poisoned")`, and through `submit_order` that failure mode is now gone.
    /// Deliberate, and not merely collateral to the list fix. `lock_recover` is
    /// the idiom everywhere else in this client and in the data client, for the
    /// reason it was adopted: this mutex guards a mirror of venue state, a
    /// poisoning means some other thread panicked mid-update, and refusing
    /// every subsequent submission forever is a worse answer than recovering
    /// the guard and continuing against a possibly-stale mirror that the next
    /// venue message corrects. A caller that saw the old error had no recovery
    /// for it either.
    fn commit_submitted(
        &self,
        submitted: OrderSubmitted,
        client_order_id: &ClientOrderId,
        strategy_id: nautilus_model::identifiers::StrategyId,
        instrument_id: InstrumentId,
        init: &nautilus_model::events::OrderInitialized,
        ts_command: UnixNanos,
    ) {
        {
            let mut state = lock_recover(&self.state, "exec state");
            state.orders.insert(
                *client_order_id,
                OrderRecord {
                    strategy_id,
                    instrument_id,
                    order_side: init.order_side,
                    order_type: init.order_type,
                    quote_quantity: init.quote_quantity,
                    status: OrderStatus::Submitted,
                    venue_order_id: None,
                    ts_last: ts_command,
                    seen_trades: std::collections::HashSet::new(),
                },
            );
            state.prune();
        }
        // Through a context rather than off the emitter field directly, so the
        // command path observes sink loss on the same rule the reader does. It
        // used to be the one emission that bypassed every guard.
        self.exec_context()
            .emit(|e| e.send_order_event(OrderEventAny::Submitted(submitted)));
    }

    fn exec_context(&self) -> ExecContext {
        ExecContext {
            emitter: self.emitter.clone(),
            state: Arc::clone(&self.state),
            instruments: Arc::clone(&self.instruments),
            pending: Arc::clone(&self.pending),
            trader_id: self.core.trader_id,
            account_id: self.core.account_id,
            account_type: self.config.account_type,
            sim: self.sim,
            // A context owns whatever generation is live when it is built, and
            // owns none when none is. `connect()` issues the generation before
            // it builds the reader's and the pump's contexts, so those always
            // own one; a command-path context raised before a connection or
            // after a stop owns none and is limited accordingly.
            epoch: match self.generation.load(Ordering::Acquire) {
                NO_GENERATION => None,
                live => Some(live),
            },
            generation: Arc::clone(&self.generation),
            sink: Arc::clone(&self.sink),
            sink_dead: Arc::clone(&self.sink_dead),
        }
    }

    fn dispatch_order(&self, cmd: &ExecWsCommand) -> anyhow::Result<()> {
        if let Err(err) = self.send_ws(cmd) {
            // The WS command channel is gone (reconnect exhausted, or the client
            // was stopped), so the command never reached the venue. Nautilus only
            // logs an Err from cancel_order/modify_order (no event), so without
            // this a cancel/modify would sit forever in PendingCancel/PendingUpdate
            // (and a submit in Submitted) with no reject to restore it. Synthesize
            // the matching reject here and report success: the reject event is the
            // signal, not the return value, which is the same contract the
            // reader's undelivered-command path answers under.
            let ctx = self.exec_context();
            synthesize_transport_reject(cmd, &err, &ctx);
            Ok(())
        } else {
            Ok(())
        }
    }

    /// Pull the account of the ledger the live dial boarded, forward it, and
    /// block until nautilus has applied it - the account row `connect` promises
    /// before it returns.
    ///
    /// After the dial, not before it, because the upgrade is what can replace
    /// the ledger: under `reset_account_on_reconnect` a pull taken first read
    /// the ledger the upgrade then discarded. And checked against the dial,
    /// because the pull looks the account up by name, so a replacement another
    /// socket makes in between hands it a ledger this dial was never served
    /// on; that replacement evicts this dial as well, so the answer is to fail
    /// the connect, which a host retries, rather than to apply either view.
    ///
    /// A `connect` that runs while the host still holds an older ledger's row
    /// forwards the pull as a replacement - completeness flag and zero rows,
    /// see `ExecState::admit_account_snapshot` - which is how a host that kept
    /// its cache across a reset is told the old ledger's currencies are gone.
    ///
    /// Forwarding only queues an event, which the runner applies to the cache
    /// asynchronously; the wait proves application by the event's own id, so
    /// a row left by an earlier connect cannot satisfy it. It depends on the
    /// host applying account events while connect is still pending
    /// (nautilus@0.70, `PendingEvents::push_exec_event`): `LiveNode` applies an
    /// `ExecutionEvent::Account` at once and defers every other execution event,
    /// under both `start()` and `run()`, which share one exec-connect path
    /// (`connect_exec_phase`). A degraded pull is applied and connect succeeds: one
    /// currency nautilus cannot represent must not refuse a host forever. The
    /// replacement then stays owed, and the next dial names no established
    /// ledger, so the venue offers a capture again.
    ///
    /// The pull bypasses the `HavocFilter` that pushed frames pass through, by
    /// design: it is a point-in-time query, not a tape frame. The internal
    /// redial runs no pull at all; it names the ledger it holds on the upgrade,
    /// and the venue sends a capture only when the ledger boarded differs - so
    /// an update lost on a ledger the host already knows stays lost, which is
    /// what an armed `DropNextAccountUpdate` asks for. See the reattach comment
    /// in `lifecycle.rs`.
    ///
    /// Every failure is fatal. Warn-and-continue would silently recreate the
    /// first-fill cache miss this pull exists to eliminate.
    ///
    /// Returns the dial it confirmed against; the caller re-checks it with
    /// `dial_still_live` while opening the delivery barrier.
    async fn establish_account(&self, http_base_url: &str) -> anyhow::Result<u64> {
        let dial = lock_recover(&self.state, "exec state").account.dials;
        let state = fetch_account(
            &self.http,
            &self.http_quota,
            http_base_url,
            self.config.account_id,
        )
        .await
        .context("initial account snapshot")?;
        note_account_label(&state, self.config.account_id);
        {
            let mirror = lock_recover(&self.state, "exec state");
            let pulled = state.order.as_ref().map(|order| order.ledger.as_str());
            ensure!(
                Self::dial_still_live(&mirror.account, dial)
                    && pulled.is_some()
                    && pulled == mirror.account.bound.as_deref(),
                "account {} changed ledger while connecting (the pull read {:?}, the socket boarded \
                 {:?}); another connection replaced it, so retry",
                self.config.account_id,
                pulled,
                mirror.account.bound,
            );
        }
        let Some(forwarded) = handle_account_state(&state, &self.exec_context(), Some(dial)) else {
            let mirror = lock_recover(&self.state, "exec state");
            // Refused because the dial went away between the check above and
            // admission: fail this attempt outright, never through the
            // confirmed shortcut below, which says nothing about this dial.
            ensure!(
                Self::dial_still_live(&mirror.account, dial),
                "account {} lost its socket while connecting; another connection may have \
                 replaced it, so retry",
                self.config.account_id,
            );
            // Refused as not newer: the host already holds this capture or a
            // later one of the same ledger, from an earlier connect whose own
            // wait proved it applied. Nothing is owed.
            // Sound only against a capture an earlier wait saw nautilus apply;
            // `forwarded` moves at enqueue and proves nothing about the cache.
            if let (Some(order), Some((ledger, revision))) =
                (&state.order, &mirror.account.confirmed)
                && ledger == &order.ledger
                && *revision >= order.revision
            {
                return Ok(dial);
            }
            anyhow::bail!(
                "the initial account snapshot for {} was refused; see the warning above",
                self.config.account_id
            );
        };
        let (event_id, admitted) = (forwarded.event_id, forwarded.admitted);
        let deadline = tokio::time::Instant::now() + ACCOUNT_REGISTRATION_TIMEOUT;
        loop {
            let applied = self
                .core
                .cache()
                .account_owned(&self.core.account_id)
                .filter(|account| account.events().iter().any(|e| e.event_id == event_id));
            if let Some(account) = applied {
                if let Err(stale) = self.check_applied_account(&account, &forwarded) {
                    // The cache read `connect` seeded from was stale: account
                    // events a dropped predecessor (or a retired generation)
                    // had already queued applied after it. The frame did not
                    // do what it was built to, so nothing is confirmed or
                    // established and the next attempt starts from a fresh
                    // read of the now-drained cache. What the stale events
                    // did to the host before this check is not undone here;
                    // only a barrier on the host's connect-time dispatch
                    // could prevent it.
                    let mut mirror = lock_recover(&self.state, "exec state");
                    mirror.account.currencies.extend(stale.currencies);
                    mirror.account.established = None;
                    mirror.account.forwarded = None;
                    mirror.account.confirmed = None;
                    anyhow::bail!("account {}: {}; retry", self.core.account_id, stale.reason);
                }
                if let Some(order) = &state.order {
                    let mut mirror = lock_recover(&self.state, "exec state");
                    mirror.account.confirmed = Some((order.ledger.clone(), order.revision));
                    // Observed, so it establishes whatever admission could not
                    // predict: a wallet host, or a first state that created
                    // the row and was taken without the negative-total check.
                    // Only a whole pull, and only of the ledger still bound.
                    if admitted != Admitted::Degraded
                        && mirror.account.bound.as_deref() == Some(order.ledger.as_str())
                    {
                        mirror.account.established = Some(order.ledger.clone());
                    }
                }
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                // Not applied, so the host does not hold the view this adapter
                // would otherwise claim: the next dial must still ask for it,
                // and no later connect may take this capture as confirmed.
                let mut mirror = lock_recover(&self.state, "exec state");
                if admitted == Admitted::Replacement {
                    mirror.account.established = None;
                }
                mirror.account.forwarded = None;
                anyhow::bail!(
                    "account {} not applied after {:?}",
                    self.core.account_id,
                    ACCOUNT_REGISTRATION_TIMEOUT
                );
            }
            tokio::time::sleep(ACCOUNT_REGISTRATION_POLL).await;
        }
        Ok(dial)
    }

    /// Whether the dial a connect confirmed its account against is still the
    /// one in use and still open. Asked under the exec-state guard, by the
    /// caller that opens the delivery barrier in the same hold, so no dial can
    /// board or drop between the answer and the release.
    fn dial_still_live(account: &AccountOrder, dial: u64) -> bool {
        account.dials == dial && account.live
    }

    /// Whether the host's account row, read once the connect-time pull is
    /// seen applied, holds what that pull was built to leave there.
    ///
    /// `connect` builds a replacement from a cache read taken before the pull,
    /// and account events a dropped predecessor client or this client's own
    /// retired generation had already queued can apply after that read. The
    /// exec channel is FIFO, so once the pull is applied every such event has
    /// applied too, and its effect is visible here. No barrier this adapter
    /// owns could be put in front of the read instead: nothing on the runner's
    /// queue round-trips without mutating the account. So the check is of the
    /// effect, not the cause, which also keeps it independent of event history
    /// purging and of how many events the queue held:
    ///
    /// - every outcome: the row's type is the configured one, since nautilus
    ///   applies by the cached type and a queued event can create the row;
    /// - a replacement: a currency it did not carry is all zero (total, locked
    ///   and free - a stale lock on a zero total is still stale), which fails
    ///   when nautilus skipped the completeness flag for a later-stamped stale
    ///   event or the currency was unknown to the read;
    /// - a replacement on a margin account: both margin maps hold exactly the
    ///   margins it carried. A non-empty replacement replaces them wholesale,
    ///   but an empty one routes no margins at all, and a margin-only
    ///   predecessor event leaves its rows standing. The currencies returned
    ///   are seeded into the next attempt's zero rows, which is what makes its
    ///   replacement non-empty and able to clear them.
    fn check_applied_account(
        &self,
        account: &nautilus_model::accounts::AccountAny,
        forwarded: &ForwardedAccount,
    ) -> Result<(), StaleCache> {
        use nautilus_model::accounts::AccountAny;
        let cached_type = account_type_of(account);
        if cached_type != self.config.account_type {
            return Err(StaleCache {
                reason: format!(
                    "the host's cache holds it as a {cached_type:?} account, but this client is \
                     configured for {:?}; nautilus applies states by the cached type",
                    self.config.account_type
                ),
                currencies: Vec::new(),
            });
        }
        if forwarded.admitted != Admitted::Replacement {
            return Ok(());
        }
        let carried: std::collections::HashSet<Currency> = forwarded
            .balances
            .iter()
            .map(|balance| balance.currency)
            .collect();
        let mut stale: Vec<String> = account
            .balances()
            .iter()
            .filter(|(currency, balance)| {
                !carried.contains(currency)
                    && !(balance.total.is_zero()
                        && balance.locked.is_zero()
                        && balance.free.is_zero())
            })
            .map(|(currency, _)| currency.code.to_string())
            .collect();
        let mut margins_match = true;
        if let AccountAny::Margin(margin) = account {
            let per_instrument: Vec<&MarginBalance> = forwarded
                .margins
                .iter()
                .filter(|row| row.instrument_id.is_some())
                .collect();
            let per_currency: Vec<&MarginBalance> = forwarded
                .margins
                .iter()
                .filter(|row| row.instrument_id.is_none())
                .collect();
            margins_match = margin.margins.len() == per_instrument.len()
                && margin.account_margins.len() == per_currency.len()
                && per_instrument.iter().all(|row| {
                    row.instrument_id
                        .and_then(|id| margin.margins.get(&id))
                        .is_some_and(|held| held == *row)
                })
                && per_currency.iter().all(|row| {
                    margin
                        .account_margins
                        .get(&row.currency)
                        .is_some_and(|held| held == *row)
                });
            if !margins_match {
                stale.extend(
                    margin
                        .margins
                        .values()
                        .chain(margin.account_margins.values())
                        .map(|row| row.currency.code.to_string()),
                );
            }
        }
        if stale.is_empty() && margins_match {
            return Ok(());
        }
        Err(StaleCache {
            reason: "account events queued before this connect applied after its cache read, so \
                     the replacement left rows it was built to clear"
                .to_owned(),
            currencies: stale,
        })
    }

    /// Snapshot the transport pieces one venue-truth query needs, cloneable
    /// into spawned tasks (`query_order`). Built per call so it always sees
    /// the current WS command channel and havoc-scaled timeout.
    fn venue_query(&self) -> VenueQuery {
        VenueQuery {
            ws_cmd: self.ws_cmd.clone(),
            pending: Arc::clone(&self.pending),
            timeout_secs: request_timeout_secs(&self.config.havoc, self.sim),
        }
    }
}

/// The websocket request/reply transport for venue-truth queries. A query is
/// correlated to its reply through `pending` by the echoed `request_id`, since
/// the reply shares the socket with unsolicited execution events.
///
/// Delivery is havoc-able, content is not: the reply is always a truthful
/// engine book read, but on the WS carrier it classifies as execution, so an
/// armed `DelayAcks` holds it and `GoDark` drops it - a lost or late reply
/// surfaces here as a timeout, exercising the consumer's query-timeout path
/// without ever letting havoc alter what the venue says.
#[derive(Clone)]
struct VenueQuery {
    ws_cmd: Option<UnboundedSender<ExecWsCommand>>,
    pending: Arc<Mutex<PendingQueries>>,
    timeout_secs: u64,
}

impl VenueQuery {
    async fn order_status(
        &self,
        client_order_id: Option<String>,
        open_only: bool,
    ) -> anyhow::Result<OrderStatusSnapshot> {
        let target = client_order_id.clone();
        let request_id = UUID4::new().to_string();
        let (reply_rx, _slot) = self.register_ws_query(
            |pending, tx| drop(pending.orders.insert(request_id.clone(), tx)),
            |pending| drop(pending.orders.remove(&request_id)),
            ExecWsCommand::QueryOrders {
                request_id: request_id.clone(),
                client_order_id,
                open_only,
            },
        )?;
        let snapshot = self.await_reply(reply_rx, &request_id).await?;
        // The frontier rule applied to an answer: a targeted query resolves one
        // order's in-flight state, so a reply carrying a row for any other
        // order, or more than one row, answered a different question and is
        // refused outright. Discarding the stray row instead would turn an
        // unusable answer into "the venue has no such order", which a host
        // running full-history open-order checks resolves locally as missing;
        // an error leaves its coverage incomplete and the order untouched. The
        // venue does filter correctly today; this is the adapter declining to
        // rest a probe's correctness on the other end's filter.
        if let Some(target) = target {
            if let Some(stray) = snapshot
                .orders
                .iter()
                .find(|info| info.client_order_id != target)
            {
                anyhow::bail!(
                    "targeted order query for {target} answered with a row for {}",
                    stray.client_order_id
                );
            }
            if snapshot.orders.len() > 1 {
                anyhow::bail!(
                    "targeted order query for {target} answered with {} rows",
                    snapshot.orders.len()
                );
            }
        }
        Ok(snapshot)
    }

    async fn fill_history(&self, client_order_id: Option<String>) -> anyhow::Result<FillSnapshot> {
        let request_id = UUID4::new().to_string();
        let (reply_rx, _slot) = self.register_ws_query(
            |pending, tx| drop(pending.fills.insert(request_id.clone(), tx)),
            |pending| drop(pending.fills.remove(&request_id)),
            ExecWsCommand::QueryFills {
                request_id: request_id.clone(),
                client_order_id,
            },
        )?;
        self.await_reply(reply_rx, &request_id).await
    }

    /// Register the waiter before sending the command, so a reply racing back
    /// faster than this task resumes still finds its slot. The returned slot
    /// owns the unregistration and is armed before the send, so every way the
    /// query ends - a send failure, a timeout, a reply, or the awaiting future
    /// dropped by a host deadline - removes the entry. The caller must hold
    /// the slot for as long as it awaits the reply.
    fn register_ws_query<T, F: FnOnce(&mut PendingQueries)>(
        &self,
        register: impl FnOnce(&mut PendingQueries, tokio::sync::oneshot::Sender<T>),
        unregister: F,
        cmd: ExecWsCommand,
    ) -> anyhow::Result<(tokio::sync::oneshot::Receiver<T>, WaiterSlot<F>)> {
        let tx = self
            .ws_cmd
            .as_ref()
            .context("mogwai execution client is not connected")?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        register(
            &mut lock_recover(&self.pending, "pending queries"),
            reply_tx,
        );
        let slot = WaiterSlot {
            pending: Arc::clone(&self.pending),
            unregister: Some(unregister),
        };
        if tx.send(cmd).is_err() {
            anyhow::bail!("send execution websocket query command: channel closed");
        }
        Ok((reply_rx, slot))
    }

    /// Await the correlated reply, bounding the wait by the (havoc-scaled)
    /// request timeout - the same ceiling the remaining HTTP fetches get from
    /// their client. The caller's `WaiterSlot` cleans the pending entry up, so
    /// a reply that straggles in later is logged as unsolicited rather than
    /// leaking.
    async fn await_reply<T>(
        &self,
        reply_rx: tokio::sync::oneshot::Receiver<T>,
        request_id: &str,
    ) -> anyhow::Result<T> {
        let timeout = std::time::Duration::from_secs(self.timeout_secs.max(1));
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(snapshot)) => Ok(snapshot),
            // The sender was dropped without a reply: stop() drained the
            // pending map (client stopping), so fail fast.
            Ok(Err(_)) => anyhow::bail!("venue query abandoned: execution client stopped"),
            Err(_) => {
                anyhow::bail!(
                    "venue query {request_id} timed out after {}s (reply delayed or dropped)",
                    self.timeout_secs.max(1)
                )
            }
        }
    }
}

/// In-flight venue-truth query waiters, correlation id -> reply sender.
#[derive(Debug, Default)]
struct PendingQueries {
    orders: HashMap<String, tokio::sync::oneshot::Sender<OrderStatusSnapshot>>,
    fills: HashMap<String, tokio::sync::oneshot::Sender<FillSnapshot>>,
}

/// One registered query waiter's unregistration, run on drop. Owned by the
/// task awaiting the reply, so a host deadline that drops that future still
/// removes the entry; removing one the reader already took on a reply is a
/// no-op.
struct WaiterSlot<F: FnOnce(&mut PendingQueries)> {
    pending: Arc<Mutex<PendingQueries>>,
    unregister: Option<F>,
}

impl<F: FnOnce(&mut PendingQueries)> Drop for WaiterSlot<F> {
    fn drop(&mut self) {
        if let Some(unregister) = self.unregister.take() {
            unregister(&mut lock_recover(&self.pending, "pending queries"));
        }
    }
}

/// Picks the one row a singular order query asked for, or proves there is
/// none. `Ok(None)` is reserved for a reply that genuinely holds no row with
/// the requested identity, because a host running full-history open-order
/// checks resolves that answer locally as a missing order. A row that matches
/// one requested identifier and contradicts another, a second match, or a
/// match on the wrong instrument is unusable evidence and errs, which leaves
/// the host's coverage incomplete rather than resolving anything. Existence is
/// decided by order identity before the instrument is checked, so an
/// instrument conflict cannot pass for absence.
fn select_order_row<'a>(
    rows: &'a [OrderStatusInfo],
    client_order_id: Option<&str>,
    venue_order_id: Option<&str>,
    instrument_id: Option<InstrumentId>,
) -> anyhow::Result<Option<&'a OrderStatusInfo>> {
    if client_order_id.is_none() && venue_order_id.is_none() {
        anyhow::bail!("singular order query names neither a client nor a venue order id");
    }
    let mut found: Option<&OrderStatusInfo> = None;
    for info in rows {
        let client_match = client_order_id.map(|id| info.client_order_id == id);
        let venue_match = venue_order_id.map(|id| info.venue_order_id == id);
        if client_match != Some(true) && venue_match != Some(true) {
            continue;
        }
        if client_match == Some(false) || venue_match == Some(false) {
            anyhow::bail!(
                "order row {} / {} contradicts the requested identity",
                info.client_order_id,
                info.venue_order_id
            );
        }
        if found.replace(info).is_some() {
            anyhow::bail!("more than one order row matches the requested identity");
        }
    }
    if let (Some(info), Some(instrument_id)) = (found, instrument_id)
        && (instrument_id.venue != *MOGWAI_VENUE
            || symbol_from_instrument(instrument_id) != info.symbol)
    {
        anyhow::bail!(
            "order row {} is on {}, not the requested {instrument_id}",
            info.client_order_id,
            info.symbol
        );
    }
    Ok(found)
}

/// Converts one venue-truth `QueryOrders` row into the nautilus report,
/// dropping the row with a warning when a wire value cannot represent - the
/// same discipline every other wire-to-nautilus conversion in this module
/// applies.
fn order_status_report_from_info(
    info: &OrderStatusInfo,
    instruments: &Arc<Mutex<HashMap<Symbol, InstrumentDef>>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> Option<OrderStatusReport> {
    let client_order_id = wire_client_order_id(&info.client_order_id)?;
    let venue_order_id = wire_venue_order_id(&info.venue_order_id)?;
    let Some(def) = instrument_def(instruments, &info.symbol) else {
        tracing::warn!(
            symbol = %info.symbol,
            order = %info.client_order_id,
            "dropping order status report: no instrument def (cache not seeded?)"
        );
        return None;
    };
    let convert_qty = |value, label| {
        convert::quantity(value, def.size_precision)
            .map_err(|err| {
                tracing::warn!(
                    order = %info.client_order_id,
                    field = label,
                    error = %err,
                    "dropping order status report: unrepresentable quantity"
                );
            })
            .ok()
    };
    let quantity = convert_qty(info.quantity, "quantity")?;
    let filled = convert_qty(info.filled_qty, "filled_qty")?;
    let instrument_id = convert::instrument_id(&def)
        .map_err(|err| {
            tracing::warn!(
                order = %info.client_order_id,
                error = %err,
                "dropping order status report: unrepresentable instrument symbol"
            );
        })
        .ok()?;
    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        Some(client_order_id),
        venue_order_id,
        // `OrderStatusReport` takes the side as an option since nautilus 0.63
        // dropped the `NoOrderSide` sentinel. Every order the venue reports has
        // a real side, so this is always `Some`.
        Some(convert::nautilus_side(info.side)),
        convert::nautilus_order_type(info.order_type),
        convert::nautilus_time_in_force(info.time_in_force),
        convert::nautilus_order_status(info.status),
        quantity,
        filled,
        UnixNanos::from(info.ts_accepted),
        UnixNanos::from(info.ts_last),
        ts_init,
        None,
    );
    let convert_px = |value, label| {
        convert::price(value, def.price_precision)
            .map_err(|err| {
                tracing::warn!(
                    order = %info.client_order_id,
                    field = label,
                    error = %err,
                    "dropping order status report: unrepresentable price"
                );
            })
            .ok()
    };
    // A stop-limit report without its limit price is unreconcilable, and one
    // without its trigger price says nothing about what the venue is waiting
    // for - both are set here rather than left at the constructor's `None`.
    if let Some(value) = info.price {
        report = report.with_price(convert_px(value, "price")?);
    }
    if let Some(value) = info.trigger_price {
        // The venue has one trigger reference and only one: the last trade.
        report = report
            .with_trigger_price(convert_px(value, "trigger_price")?)
            .with_trigger_type(TriggerType::LastPrice);
    }
    if let Some(ts) = info.ts_triggered {
        report = report.with_ts_triggered(UnixNanos::from(ts));
    }
    // The trailing metadata, without which nautilus cannot rebuild an
    // external trailing order from this report at all - both trailing order
    // constructors require the offset and its type. The venue trails by an
    // absolute price distance (the only offset form `wire_trail_offset`
    // admits), so the type is always `Price`. An unactivated trailing order
    // is the shape that legitimately reports no trigger beside a stated
    // offset and an activation price; reconciliation reads a null trigger as
    // an omitted field, not a trigger amendment.
    if let Some(value) = info.trail_offset {
        report = report
            .with_trailing_offset(value)
            .with_trailing_offset_type(nautilus_model::enums::TrailingOffsetType::Price)
            .with_trigger_type(TriggerType::LastPrice);
    }
    if let Some(value) = info.limit_offset {
        report = report.with_limit_offset(value);
    }
    if let Some(value) = info.activation_price {
        report = report.with_activation_price(convert_px(value, "activation_price")?);
    }
    if let Some(position_id) = &info.position_id {
        let position_id = PositionId::new_checked(position_id)
            .map_err(|err| {
                tracing::warn!(
                    order = %info.client_order_id,
                    field = "position_id",
                    error = %err,
                    "dropping order status report: unrepresentable venue position id"
                );
            })
            .ok()?;
        report = report.with_venue_position_id(position_id);
    }
    Some(
        report
            .with_reduce_only(info.reduce_only)
            .with_post_only(info.post_only),
    )
}

/// Converts one venue-truth `QueryFills` row into the nautilus fill report,
/// with the same drop-and-warn discipline as `order_status_report_from_info`.
fn fill_report_from_wire(
    fill: &mogwai_protocol::OrderFilled,
    instruments: &Arc<Mutex<HashMap<Symbol, InstrumentDef>>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> Option<FillReport> {
    let client_order_id = wire_client_order_id(&fill.client_order_id)?;
    let venue_order_id = wire_venue_order_id(&fill.venue_order_id)?;
    let Some(def) = instrument_def(instruments, &fill.symbol) else {
        tracing::warn!(
            symbol = %fill.symbol,
            trade = %fill.trade_id,
            "dropping fill report: no instrument def (cache not seeded?)"
        );
        return None;
    };
    let warn_drop = |label: &str, err: &dyn std::fmt::Display| {
        tracing::warn!(
            trade = %fill.trade_id,
            field = label,
            error = %err,
            "dropping fill report: unrepresentable value"
        );
    };
    let trade_id = match TradeId::new_checked(&fill.trade_id) {
        Ok(trade_id) => trade_id,
        Err(err) => {
            warn_drop("trade_id", &err);
            return None;
        }
    };
    let last_qty = match convert::quantity(fill.last_qty, def.size_precision) {
        Ok(last_qty) => last_qty,
        Err(err) => {
            warn_drop("last_qty", &err);
            return None;
        }
    };
    let last_px = match convert::price(fill.last_px, def.price_precision) {
        Ok(last_px) => last_px,
        Err(err) => {
            warn_drop("last_px", &err);
            return None;
        }
    };
    let commission_currency = match Currency::from_str(&fill.commission_currency) {
        Ok(currency) => currency,
        Err(err) => {
            warn_drop("commission_currency", &err);
            return None;
        }
    };
    let commission = match convert::money(fill.commission, commission_currency) {
        Ok(commission) => commission,
        Err(err) => {
            warn_drop("commission", &err);
            return None;
        }
    };
    let position_id = fill
        .position_id
        .as_deref()
        .and_then(|id| PositionId::new_checked(id).ok());
    let instrument_id = match convert::instrument_id(&def) {
        Ok(id) => id,
        Err(err) => {
            warn_drop("symbol", &err);
            return None;
        }
    };
    // The wire's own liquidity side, mapped one to one (the fill event
    // handler maps it the same way). `FillReport` still has no `info` bag. Nautilus
    // constructs the reconciled fill with empty info.
    Some(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        convert::nautilus_side(fill.side),
        last_qty,
        last_px,
        commission,
        match fill.liquidity_side {
            mogwai_protocol::LiquiditySide::Maker => LiquiditySide::Maker,
            mogwai_protocol::LiquiditySide::Taker => LiquiditySide::Taker,
        },
        Some(client_order_id),
        position_id,
        UnixNanos::from(fill.ts_event),
        ts_init,
        None,
    ))
}

#[async_trait(?Send)]
impl ExecutionClient for MogwaiExecutionClient {
    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *MOGWAI_VENUE
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    /// Refused. Every account state this adapter emits is a venue capture,
    /// admitted against the venue's snapshot order (ledger and revision) under
    /// the exec-state guard. A host-built state carries no such order, and
    /// nautilus applies account states in arrival order, so one emitted here
    /// would overwrite venue balances and replace both margin maps with
    /// whatever the caller supplied - and could set the completeness flag in
    /// `info` and zero currencies the venue still holds - with nothing able to
    /// put it in order. The venue is the sole authority for the money this
    /// adapter reports (`reference/nautilus.md`), so the entry point that
    /// would let a host outrank it is closed rather than half-ordered.
    /// Nautilus's own live path never calls it.
    fn generate_account_state(
        &self,
        _balances: Vec<AccountBalance>,
        _margins: Vec<MarginBalance>,
        _reported: bool,
        _ts_event: UnixNanos,
        _info: Option<nautilus_core::Params>,
    ) -> anyhow::Result<()> {
        anyhow::bail!(
            "the mogwai adapter does not emit host-generated account states for {}: the venue is \
             the sole authority for its balances and margins, and a host-built state carries no \
             snapshot order to admit it by",
            self.core.account_id
        )
    }

    fn start(&mut self) -> anyhow::Result<()> {
        if self.core.is_started() {
            return Ok(());
        }

        // A `None` here is not fatal on its own - `start()` is also called in
        // contexts with no runner - but it is the only chance this thread has
        // to see the runner's thread-local, so say so rather than swallowing
        // it. `connect()` refuses later if nothing ever installs a sender.
        if let Some(sender) = try_get_exec_event_sender() {
            // The witness is installed from the same sender in the same step,
            // so the two can never describe different channels. Replacing it
            // here rather than cloning it per generation is what lets a later
            self.install_sink(sender);
        } else if !self.emitter.is_initialized() {
            tracing::warn!(
                "no execution event sender on this thread at start(): connect() will refuse \
                 until one is installed"
            );
        }
        self.core.set_started();
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.ws_cmd = None;
        // Before the aborts, not after. Abortion is asynchronous, so a task is
        // resident until it is not, and clearing the generation first is what
        // makes a late task refuse on its own rather than emit into a client
        // the host has stopped. This is the same ordering the sink-loss
        // retirement uses, and it is what the stray-task rule asks for by a different route:
        // the emitter a stray task holds is still perfectly able to send.
        //
        // Under the exec-state guard, because account admission asks
        // `ExecContext::is_live` under it and then moves the snapshot watermark
        // and emits before releasing it; retiring outside the guard could land
        // between that question and the emit.
        {
            let _guard = lock_recover(&self.state, "exec state");
            self.generation.store(NO_GENERATION, Ordering::Release);
        }
        abort_tasks(&self.task_handles);
        self.retire_connected_flag();
        // Drop every in-flight query waiter's sender so a report generator
        // blocked on a reply over the now-dead socket errors out immediately
        // (oneshot RecvError) instead of waiting out its full timeout.
        {
            let mut pending = lock_recover(&self.pending, "pending queries");
            pending.orders.clear();
            pending.fills.clear();
        }
        // The group ring is transport state, never mirror state, so it dies with
        // the transport. `reset()` cleared it only incidentally, by replacing
        // the whole `ExecState`; a plain stop-and-connect left it standing, and
        // a list id repeating across generations - nautilus ids are per-strategy
        // and a restarted strategy reuses them - would then attribute the new
        // generation's group refusal to the old generation's legs, rejecting
        // orders that were never refused. The mirror's orders and account
        // watermark deliberately survive a stop; these do not, because their
        // whole purpose is to answer a refusal from the socket that just died.
        lock_recover(&self.state, "exec state").groups.clear();
        self.core.set_stopped();
        self.core.set_disconnected();
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        // Mirror MogwaiDataClient::reset: stop first (abort tasks, drop the WS
        // command channel), then clear the reconciliation mirror. Without this
        // the default no-op `reset` leaves ExecState.orders and the account
        // staleness watermark populated across a stop/start, so a prior
        // passenger's orders leak into the next passenger's status/fill reports
        // and its watermark makes the new passenger's first account snapshot
        // look stale.
        self.stop()?;
        let mut state = lock_recover(&self.state, "exec state");
        *state = ExecState::default();
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        // A client owns exactly one transport generation. This cleanup is
        // unconditional and independent of the component started flag: a host
        // may reconnect after stop. It may never connect without starting - see
        // the emitter guard below, which refuses that ordering outright. The
        // host-facing statement of this contract is `docs/adapter-lifecycle.md`.
        self.ws_cmd = None;
        abort_tasks(&self.task_handles);
        self.retire_connected_flag();
        {
            let mut pending = lock_recover(&self.pending, "pending queries");
            pending.orders.clear();
            pending.fills.clear();
        }
        // Refuse a deaf connection outright. The sender that carries
        // every venue event to nautilus is resolved from
        // `try_get_exec_event_sender`, which reads a `thread_local!` set on the
        // runner's thread; there is no process-wide slot to fall back to. A
        // host whose `start()` ran on any other thread therefore never installs
        // one, and `send_order_event` on an emitter without a sender only
        // writes `log::warn!("Cannot send order event: sender not
        // initialized")`: no error, no return value. So such a host gets a
        // client that reads as connected and is not - accepts, fills, cancels
        // and rejects all vanish for the life of the connection, silently.
        //
        // A second, narrower hazard this guard used to describe is gone as of
        // nautilus 0.63. The emitter held its sender by value on a `Clone`
        // type, so every `exec_context()` clone - the WS pump's above all -
        // froze whatever sender state existed when it was taken, and a sender
        // installed afterwards never reached the pump while `submit_order`
        // kept emitting `Submitted` off the live field. 0.63 moved the sender
        // into a shared `ArcSwapOption` that all clones observe, so that
        // asymmetry cannot arise. It does not retire this guard: a sender that
        // was never obtainable is still never installed, and the drop is still
        // silent. Closing that needs the sender to be reachable off the
        // runner's thread, which is filed upstream.
        //
        // No shipped host hits this: nautilus's own kernel starts clients
        // before connecting them, on one current-thread runtime. So this is a
        // host-ordering contract we state and enforce, not a repair of an
        // ordering we expect.
        //
        // The sender cannot simply be resolved here for everyone:
        // `try_get_exec_event_sender` reads a thread-local set on the runner's
        // thread, and this async fn may already be polled on another. Try it
        // anyway - it costs nothing and succeeds whenever connect really is on
        // that thread - and refuse loudly when it does not, rather than
        // proceeding into a run whose every venue event is dropped.
        if !self.emitter.is_initialized()
            && let Some(sender) = try_get_exec_event_sender()
        {
            self.install_sink(sender);
        }
        ensure!(
            self.emitter.is_initialized(),
            "execution event sender not initialized: call start() on the runner's thread before \
             connect(), or every order event this connection receives would be dropped silently"
        );
        // This connection is a new generation. Issuing it here, after the sink
        // guard and before anything is spawned, is what makes the guard and the
        // generation agree: a context can only exist for a generation whose
        // sink was proven installed. `sink_dead` is cleared with it, because a
        // previous generation's loss says nothing about this runner - a host
        // that reinstalled a sender and reconnected deserves a live client.
        self.next_generation += 1;
        let generation = self.next_generation;
        self.sink_dead.store(false, Ordering::Release);
        // Under the exec-state guard for the reason `stop` gives.
        {
            let _guard = lock_recover(&self.state, "exec state");
            self.generation.store(generation, Ordering::Release);
        }
        let http_base_url = self.config.http_base_url();
        // The execution client rides only the affine map; the tape boundary in
        // the envelope is the data client's concern.
        let sim = fetch_clock_or_identity(&self.http, &http_base_url)
            .await
            .0
            .sim;
        self.sim = sim;
        let conn = conn_havoc(&self.config.havoc);
        self.http_quota = HttpQuota::from_conn(&conn, sim);
        seed_instruments(
            &self.http,
            &self.http_quota,
            &http_base_url,
            &self.instruments,
        )
        .await?;
        if let Some(havoc) = &self.config.havoc {
            // Same scaled timeout as dispatch_order: the configured
            // conn.request_timeout_secs, not the default.
            let timeout_secs = request_timeout_secs(&self.config.havoc, sim);
            ship_venue_havoc(
                &self.http,
                &http_base_url,
                havoc,
                self.config.account_id,
                timeout_secs,
            )
            .await?;
        }
        // What the host's cache already holds for this account, seeded into the
        // snapshot bookkeeping before anything is admitted: the currencies a
        // ledger replacement must zero, and the latest stamp it must not fall
        // behind. The cache can be older than this adapter - a reset client, or
        // a host that kept its cache across a new one - so neither can be left
        // to what this instance happens to have forwarded.
        if let Some(account) = self.core.cache().account_owned(&self.core.account_id) {
            // The cached row's own type decides which `apply` nautilus runs,
            // not this config, and `host_applies` predicts refusals from the
            // config. A row retained under another type would make every
            // prediction about it wrong, in the unsafe direction too.
            // This read can be stale: events queued before it may still apply
            // after it, which `check_applied_account` catches once the pull
            // has applied behind them.
            let cached_type = account_type_of(&account);
            ensure!(
                cached_type == self.config.account_type,
                "the host's cache already holds account {} as a {:?} account, but this client is \
                 configured for {:?}; nautilus applies states by the cached type",
                self.core.account_id,
                cached_type,
                self.config.account_type,
            );
            let mut state = lock_recover(&self.state, "exec state");
            state.account.currencies.extend(
                account
                    .balances()
                    .keys()
                    .map(|currency| currency.code.to_string()),
            );
            // A margin's currency too: a zero balance row for it is what makes
            // an otherwise empty replacement non-empty, and only a non-empty
            // one makes a margin account replace its margin maps.
            if let nautilus_model::accounts::AccountAny::Margin(margin) = &account {
                state.account.currencies.extend(
                    margin
                        .margins
                        .values()
                        .chain(margin.account_margins.values())
                        .map(|row| row.currency.code.to_string()),
                );
            }
            if let Some(last) = account.last_event() {
                state.account.ts_floor = state.account.ts_floor.max(last.ts_event);
            }
        }
        let inbound_havoc = inbound_havoc(&self.config.havoc);

        // `ws_url` already carries the `/ws` path.
        let ws_url = self.config.ws_url();
        let (cmd_tx, cmd_rx) = unbounded_channel::<ExecWsCommand>();
        self.ws_cmd = Some(cmd_tx);
        let undelivered_ctx = self.exec_context();

        let connected = Arc::clone(&self.connected);
        let havoc_filter = Arc::new(tokio::sync::Mutex::new(HavocFilter::from_inbound(
            &inbound_havoc,
        )));
        // Exec drain pipelines the per-message havoc latency through a pump
        // rather than sleeping inline in the reader loop, which capped throughput
        // and head-of-line-blocked pings/commands (see the data client and
        // spawn_latency_pump). The pump owns a clone of the exec context and
        // applies each event to the mirror off-loop. handle_exec_message is
        // already called from off this loop - by the transport rejects
        // `dispatch_order` synthesizes on whatever thread nautilus dispatched
        // the command from, and by the reader's undelivered-command callback -
        // so moving the WS drain's calls onto the pump task adds no new sharing.
        let (deliver_tx, deliver_rx) = unbounded_channel::<HavocDelivery>();
        // The delivery barrier. The venue attaches this socket to the live tape
        // at upgrade, so frames can arrive before the post-bind reseed below has
        // read `/instruments` - and a frame naming an instrument the cache has
        // not got is dropped, not retried. The reader still enqueues; the pump
        // holds its first delivery until the reseed says go, so nothing reaches
        // a handler before the def it needs is resident. Held, not dropped: the
        // frames are real tape.
        let (delivery_ready, pump_ready) = tokio::sync::watch::channel(false);
        let pump_ctx = self.exec_context();
        let pump_handle = spawn_latency_pump(deliver_rx, move |msg| {
            let ctx = pump_ctx.clone();
            let mut pump_ready = pump_ready.clone();
            async move {
                // An `Err` means connect dropped the sender without opening
                // the barrier: it failed or was cancelled before the account
                // row was confirmed, so nothing this socket carried may reach
                // nautilus. Fail closed. A cancelled connect leaves the
                // generation live, which is why this cannot be left to the
                // generation guard.
                if pump_ready.wait_for(|open| *open).await.is_err() {
                    return;
                }
                handle_exec_message(msg, &ctx);
            }
        });
        track_task(&self.task_handles, pump_handle);

        let handler_filter = Arc::clone(&havoc_filter);
        let handler_deliver = deliver_tx.clone();
        let disconnect_filter = Arc::clone(&havoc_filter);
        let disconnect_deliver = deliver_tx;
        let task_ws_url = ws_url.clone();
        let sink_dead = Arc::clone(&self.sink_dead);
        let identity = run_identity_check(
            self.http.clone(),
            self.http_quota.clone(),
            http_base_url.clone(),
            self.config.expected_run_seed,
            "exec",
        );
        let dial_timeout = std::time::Duration::from_secs(self.config.dial_timeout_secs);
        let connected_notify = Arc::clone(&self.connected_notify);
        // The bind callbacks write the snapshot bookkeeping only while this
        // generation is live, checked under the same guard admission takes: a
        // retired reader still running after an asynchronous abort must not
        // publish its dial's ledger over the live generation's.
        let established_state = Arc::clone(&self.state);
        let boarded_state = Arc::clone(&self.state);
        let closed_state = Arc::clone(&self.state);
        let boarded_generation = Arc::clone(&self.generation);
        let closed_generation = Arc::clone(&self.generation);
        let dial_ledger = DialLedger {
            established: Box::new(move || {
                lock_recover(&established_state, "exec state")
                    .account
                    .established
                    .clone()
                    .unwrap_or_default()
            }),
            boarded: Box::new(move |ledger| {
                let mut state = lock_recover(&boarded_state, "exec state");
                if boarded_generation.load(Ordering::Acquire) != generation {
                    return;
                }
                state.account.bound = Some(ledger);
                state.account.dials += 1;
                state.account.live = true;
            }),
            closed: Box::new(move || {
                let mut state = lock_recover(&closed_state, "exec state");
                if closed_generation.load(Ordering::Acquire) != generation {
                    return;
                }
                state.account.live = false;
            }),
        };
        let reader_handle = tokio::spawn(async move {
            run_ws_connection(
                WsConnectionConfig {
                    ws_url: task_ws_url,
                    conn,
                    seed: inbound_havoc.seed,
                    connected,
                    connected_notify,
                    sim,
                    label: "exec",
                    identity,
                    dial_timeout,
                    sink_dead: Some(sink_dead),
                    ledger: Some(dial_ledger),
                },
                Some(cmd_rx),
                exec_command_to_client_message,
                Vec::new,
                move |venue_msg| {
                    let handler_filter = Arc::clone(&handler_filter);
                    let handler_deliver = handler_deliver.clone();
                    async move {
                        let mut filter = handler_filter.lock().await;
                        enqueue_havoc(&mut filter, venue_msg, sim, &handler_deliver);
                        if let Some(token) = filter.held_token() {
                            schedule_reorder_flush(
                                Arc::clone(&handler_filter),
                                token,
                                sim,
                                handler_deliver.clone(),
                            );
                        }
                    }
                },
                move || {
                    let disconnect_filter = Arc::clone(&disconnect_filter);
                    let disconnect_deliver = disconnect_deliver.clone();
                    async move {
                        let mut filter = disconnect_filter.lock().await;
                        flush_havoc_into_pump(&mut filter, sim, &disconnect_deliver);
                    }
                },
                // A command the socket swallowed is a transport failure, and it
                // is reported through exactly the path that already handles the
                // channel-closed case: the same synthesized reject, from the
                // same context. Before this existed, a submit queued in the
                // millisecond before a socket drop reached nautilus as
                // `Submitted` and then never received another event - the wedge
                // Closed for the channel-closed case, still open for the
                // writer-aborted one.
                //
                // The context is cloned here rather than resolved per call:
                // this closure lives in the reader task and `&self` is not
                // available there. Every field is an `Arc` or a `Copy` handle
                // onto the same shared state `dispatch_order` uses, so a reject
                // synthesized from it lands in the same mirror and on the same
                // emitter.
                move |cmd: ExecWsCommand| report_undelivered_command(&cmd, &undelivered_ctx),
            )
            .await;
        });

        track_task(&self.task_handles, reader_handle);
        let mut unfinished = UnfinishedConnect {
            generation: Arc::clone(&self.generation),
            state: Arc::clone(&self.state),
            tasks: Arc::clone(&self.task_handles),
            connected: Arc::clone(&self.connected),
            finished: false,
        };
        // See MogwaiDataClient::connect: a timed-out connect must abort the
        // just-spawned reader and clear the stale handle/ws_cmd so a retry does
        // not orphan the first task racing on the shared `connected` flag.
        if let Err(err) = wait_connected(
            &self.connected,
            &self.connected_notify,
            &ws_url,
            dial_timeout,
        )
        .await
        {
            abort_tasks(&self.task_handles);
            self.retire_connected_flag();
            self.ws_cmd = None;
            return Err(err);
        }
        // The post-bind reseed. Binding is what registers an unconfigured symbol
        // venue-side, so the pre-dial seed above cannot have carried its def;
        // only a read after the socket is up can, and it runs before the
        // account pull below so the pull's positions and margin rows resolve
        // against every def the bind registered.
        if let Err(err) = seed_instruments(
            &self.http,
            &self.http_quota,
            &http_base_url,
            &self.instruments,
        )
        .await
        {
            // Same teardown as a timed-out connect: leave nothing running that
            // a retry would race, and never leave the barrier shut on a live
            // pump.
            abort_tasks(&self.task_handles);
            self.retire_connected_flag();
            self.ws_cmd = None;
            return Err(err);
        }
        // The account row, from the ledger this dial actually boarded, applied
        // before anything the socket sent is let through. Same teardown on
        // failure, with the generation retired first so nothing the pump still
        // holds can reach nautilus once the barrier's sender is gone.
        //
        // The release itself happens under the exec-state guard, after the
        // dial is checked again in the same hold: a dial that dropped, or was
        // replaced by one boarding another ledger, while the pull was being
        // applied fails the connect instead of opening the pump onto it.
        let released = match self.establish_account(&http_base_url).await {
            Ok(dial) => {
                let mirror = lock_recover(&self.state, "exec state");
                if Self::dial_still_live(&mirror.account, dial) {
                    if delivery_ready.send(true).is_err() {
                        // No receiver: the pump task is already gone, so there
                        // is nothing held behind the barrier to release.
                        tracing::debug!("released the delivery barrier with no pump listening");
                    }
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(
                        "the connection to {} dropped or redialled while its account was being \
                         applied; retry",
                        self.config.account_id
                    ))
                }
            }
            Err(err) => Err(err),
        };
        if let Err(err) = released {
            {
                let mut mirror = lock_recover(&self.state, "exec state");
                self.generation.store(NO_GENERATION, Ordering::Release);
                // Whatever this connect recorded as held was never confirmed
                // to a connect that succeeded; the next dial must ask again.
                mirror.account.established = None;
            }
            abort_tasks(&self.task_handles);
            self.retire_connected_flag();
            self.ws_cmd = None;
            return Err(err);
        }
        unfinished.finished = true;
        self.core.set_connected();
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        // Build the wire order first. An unsupported side/type/TIF errors
        // out of convert::wire_* here; emitting OrderSubmitted before this - as
        // the code used to - queued a Submitted event that nautilus then had to
        // apply to an order it had already denied (Initialized -> Denied) on the
        // very same failed conversion, producing a stray event, a scary
        // invalid-transition log, and (on a later send failure) a permanently
        // Submitted mirror stray that fed the unbounded ExecState growth.
        // Converting first means a conversion failure returns before any event is
        // emitted or any mirror record exists.
        let wire = self.wire_submit(
            &cmd.client_order_id,
            cmd.instrument_id,
            cmd.position_id,
            &cmd.order_init,
        )?;
        self.announce_submitted(
            &cmd.client_order_id,
            cmd.strategy_id,
            cmd.instrument_id,
            &cmd.order_init,
            cmd.ts_init,
        )?;
        self.dispatch_order(&ExecWsCommand::Submit(wire))
    }

    /// An order list, submitted leg by leg in the list's own order.
    ///
    /// The legs go out as ordinary submits carrying their linkage, because that
    /// is what the venue models: a group id plus a rule each member holds, not a
    /// list object the venue would have to own. Order matters and is nautilus's,
    /// not ours - an `OrderList` puts the parent first, and the venue refuses a
    /// child whose parent it has not seen, so re-ordering here would break a
    /// bracket that nautilus assembled correctly.
    ///
    /// A leg that fails conversion aborts the whole list before anything is
    /// dispatched, which is the only honest failure mode: half a bracket is
    /// worse than none, and a strategy that gets a rejection for its entry can
    /// retry, while one whose stop silently never reached the venue cannot.
    fn submit_order_list(
        &self,
        cmd: nautilus_common::messages::execution::SubmitOrderList,
    ) -> anyhow::Result<()> {
        let mut wires = Vec::with_capacity(cmd.order_inits.len());
        for init in &cmd.order_inits {
            wires.push((
                init.client_order_id,
                self.wire_submit(
                    &init.client_order_id,
                    init.instrument_id,
                    cmd.position_id,
                    init,
                )?,
            ));
        }
        // Announce every leg first, then dispatch one frame. The announcement
        // is nautilus-side bookkeeping and has to precede the venue's answer;
        // the dispatch is a single `SubmitOrderGroup`, because per-leg submits
        // are what let leg one fill before leg two is admitted. That is the
        // hazard the group frame exists to close, and the venue now refuses the
        // per-leg route for linked orders outright.
        //
        // The announcement loop is pass-invariant by construction. Resolving
        // the cached order is fallible, and doing it inside the announcing loop
        // meant a failure on leg three left legs one and two already emitted as
        // `OrderSubmitted` and already mirrored, while the `?` returned before
        // `dispatch_order` - so no `SubmitGroup` frame went out, no reject was
        // synthesized, and the announced prefix sat `Submitted` forever in both
        // nautilus and the mirror. That is exactly the half-a-bracket outcome
        // the doc above claims this method prevents. Build every leg's event
        // first: the fallible pass is now entirely unobservable, and the pass
        // that emits cannot fail.
        let mut built = Vec::with_capacity(wires.len());
        for (client_order_id, wire) in wires {
            built.push((
                self.build_submitted(&client_order_id)?,
                client_order_id,
                wire,
            ));
        }
        let mut orders = Vec::with_capacity(built.len());
        let mut members = Vec::with_capacity(built.len());
        for ((submitted, client_order_id, wire), init) in built.into_iter().zip(&cmd.order_inits) {
            self.commit_submitted(
                submitted,
                &client_order_id,
                cmd.strategy_id,
                init.instrument_id,
                init,
                cmd.ts_init,
            );
            members.push(client_order_id);
            orders.push(wire);
        }
        // Remembered so an `AdmissionSubject::SubmitGroup` refusal - which names
        // the list rather than its members, because a group is refused whole -
        // can be turned back into one `OrderRejected` per leg. Without it a
        // refused bracket would leave every leg of it waiting on an answer the
        // venue has already given.
        if let Some(list_id) = group_id_of(
            orders
                .iter()
                .map(|order| order.link.as_ref().map(|link| link.order_list_id.as_str())),
        ) {
            lock_recover(&self.state, "exec state").remember_group(list_id, members);
        }
        self.dispatch_order(&ExecWsCommand::SubmitGroup(orders))
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        self.dispatch_order(&ExecWsCommand::Modify {
            client_order_id: cmd.client_order_id.to_string(),
            command_id: cmd.command_id,
            price: cmd.price.map(|p| p.as_decimal()),
            quantity: cmd.quantity.map(|q| q.as_decimal()),
            trigger_price: cmd.trigger_price.map(|p| p.as_decimal()),
        })
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        self.dispatch_order(&ExecWsCommand::Cancel {
            client_order_id: cmd.client_order_id.to_string(),
            command_id: cmd.command_id,
        })
    }

    /// Fans a batch out to `cancel_order`, child by child, so each child keeps
    /// its own `command_id` - the id the strategy recorded on that order's
    /// `PendingCancel` and the node registered for inflight tracking. The
    /// nautilus trait default only logs "not implemented" and returns `Ok`,
    /// which left every child sitting in `PendingCancel` with nothing sent to
    /// the venue (`Strategy::cancel_orders` marks them before it sends).
    ///
    /// Every child is attempted even if one fails: each was already marked
    /// pending, so stopping at the first error would strand the rest.
    /// `cancel_order` answers a transport failure with a synthesized reject and
    /// returns `Ok`, so in practice nothing here errs; the collection is for
    /// whatever a future `cancel_order` might return.
    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        let mut errors = Vec::new();
        for child in cmd.cancels {
            let client_order_id = child.client_order_id;
            if let Err(err) = self.cancel_order(child) {
                errors.push(format!("{client_order_id}: {err}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("batch cancel failed for {}", errors.join("; "))
        }
    }

    /// The execution manager's in-flight probe: query the venue's truth for
    /// one order and emit the report if the venue knows it. Follows the
    /// canonical adapter shape (e.g. kraken): spawn the async query, emit via
    /// the report channel, log-and-drop on failure (the manager retries on
    /// its own cadence). A venue that reports no such order emits nothing -
    /// "absent" is the truthful answer for a submit that never reached the
    /// accept gate.
    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        let query = self.venue_query();
        // Through a context, not a bare emitter clone. This probe is spawned,
        // so it outlives the call that made it and `stop()` can only abort it
        // asynchronously - which is the stray-task shape exactly. Cloning the emitter
        // straight into the task routed around the emission boundary, so the
        // generation guard and the sink witness both had no effect on the one
        // path most able to outlive its client.
        let ctx = self.exec_context();
        let client_order_id = cmd.client_order_id.to_string();
        let venue_order_id = cmd.venue_order_id.map(|id| id.to_string());
        let instrument_id = cmd.instrument_id;
        track_task(
            &self.task_handles,
            get_runtime().spawn(async move {
                let found = query
                    .order_status(Some(client_order_id.clone()), false)
                    .await
                    .and_then(|snapshot| {
                        let ts_init = now_unix_nanos(ctx.sim);
                        let row = select_order_row(
                            &snapshot.orders,
                            Some(&client_order_id),
                            venue_order_id.as_deref(),
                            Some(instrument_id),
                        )?;
                        row.map(|info| {
                            order_status_report_from_info(
                                info,
                                &ctx.instruments,
                                ctx.account_id,
                                ts_init,
                            )
                            .context("order row cannot be represented as a report")
                        })
                        .transpose()
                    });
                match found {
                    Ok(Some(report)) => {
                        ctx.emit(|e| e.send_order_status_report(report));
                    }
                    Ok(None) => tracing::warn!(
                        order = %client_order_id,
                        "query_order: venue has no record of this order"
                    ),
                    Err(err) => tracing::warn!(
                        order = %client_order_id,
                        error = %err,
                        "query_order failed; the manager will retry on its own cadence"
                    ),
                }
            }),
        );
        Ok(())
    }

    /// Order status reports from venue truth, not the adapter-side mirror.
    ///
    /// The mirror is populated by the same lifecycle stream havoc corrupts,
    /// so a report built from it can only repeat the client's (possibly
    /// stale) belief - in the exact fault class reconciliation exists to
    /// catch (a venue-side cancel whose event was dropped), a mirror-based
    /// report confidently confirms the stale open order. Querying the venue
    /// over the wire makes this generator a second, independent witness: the
    /// reply content is always a truthful engine book read (honest-content
    /// contract on `Command::QueryOrders`), while havoc may still
    /// delay or drop its delivery - which surfaces here as a query timeout,
    /// exercising the consumer's own timeout path.
    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let snapshot = self.venue_query().order_status(None, cmd.open_only).await?;
        let ts_init = now_unix_nanos(self.sim);
        let reports = snapshot
            .orders
            .iter()
            .filter(|info| {
                cmd.instrument_id
                    .is_none_or(|id| symbol_from_instrument(id) == info.symbol)
            })
            .filter(|info| {
                // An open order requested under open_only is always included,
                // regardless of when it last had activity: a real venue
                // mass-status returns every resting order, and reconciliation
                // passes a lookback-bounded `start`, so filtering a long-quiet
                // open order by `ts_last` used to hide it - and the manager
                // then inferred it canceled-at-venue. The time filter
                // still applies to closed/historical records (open_only false).
                (cmd.open_only && info.status.is_open())
                    || in_time_range(UnixNanos::from(info.ts_last), cmd.start, cmd.end)
            })
            .filter_map(|info| {
                order_status_report_from_info(
                    info,
                    &self.instruments,
                    self.core.account_id,
                    ts_init,
                )
            })
            .collect();
        Ok(reports)
    }

    /// The singular twin, backing the live node's targeted order-status
    /// lookups (nautilus@0.70, `LiveExecutionManager::resolve_missing_order`:
    /// the periodic open-order check queries an order it cannot find here once
    /// `open_check_missing_retries` is reached). The
    /// trait's log-and-`None` default would hand the host no venue evidence,
    /// leaving the order to its own recovery policy. Same venue-truth source
    /// as the plural generator. `Ok(None)` means the venue holds no row with
    /// the requested identity and nothing else: see `select_order_row`.
    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let target = cmd.client_order_id.map(|id| id.to_string());
        let venue_order_id = cmd.venue_order_id.map(|id| id.to_string());
        if target.is_none() && venue_order_id.is_none() {
            anyhow::bail!("singular order query names neither a client nor a venue order id");
        }
        let snapshot = self
            .venue_query()
            .order_status(target.clone(), false)
            .await?;
        let ts_init = now_unix_nanos(self.sim);
        let Some(info) = select_order_row(
            &snapshot.orders,
            target.as_deref(),
            venue_order_id.as_deref(),
            cmd.instrument_id,
        )?
        else {
            return Ok(None);
        };
        order_status_report_from_info(info, &self.instruments, self.core.account_id, ts_init)
            .map(Some)
            .context("order row cannot be represented as a report")
    }

    /// Fill reports from venue truth (see `generate_order_status_reports`):
    /// the engine books each fill exactly once regardless of how many
    /// `OrderFilled` events the wire carried, so this reply is the ground
    /// truth a duplicated or dropped fill stream reconciles against.
    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let snapshot = self.venue_query().fill_history(None).await?;
        Ok(self.fill_reports_from_snapshot(&snapshot, &cmd))
    }

    /// Position status reports from venue truth, completing the set alongside
    /// `generate_order_status_reports` and `generate_fill_reports`.
    ///
    /// These used to be rebuilt from the adapter-side account-snapshot mirror,
    /// which is populated by the same pushed `AccountState` stream havoc
    /// corrupts - and mogwai ships a divergence, `DropNextAccountUpdate`, whose
    /// entire purpose is swallowing one of those pushes. A mirror-built report
    /// therefore confidently confirms a stale position in precisely the fault
    /// class position reconciliation exists to catch, which is the same
    /// argument that moved the order and fill generators onto the venue-truth
    /// surface.
    ///
    /// `GET /account` is the truthful source and is deliberately not the pushed
    /// frame: it is a point-in-time pull that bypasses the `HavocFilter`, so an
    /// armed `DropNextAccountUpdate` cannot suppress it (see `connect`'s
    /// initial snapshot). It is also an ordinary HTTP pull that touches neither
    /// the WS command channel nor the reader, so it answers whatever the exec
    /// socket is doing - including a reconnect in progress.
    ///
    /// A failed pull propagates rather than falling back to any client-side
    /// belief: an error makes reconciliation fail loudly, whereas a silent
    /// fallback would reintroduce the stale confirmation this exists to remove.
    /// A 404 once reported no positions here, for a venue predating the route;
    /// that was position reconciliation going blind with a green result, and no
    /// such venue exists in one tree, so it fails like every other error.
    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let state = fetch_account(
            &self.http,
            &self.http_quota,
            &self.config.http_base_url(),
            self.config.account_id,
        )
        .await
        .context("position status venue truth")?;
        note_account_label(&state, self.config.account_id);
        // The venue's snapshot instant is the honest `ts_last` for every row:
        // the wire `Position` carries no per-symbol activity timestamp, and
        // dating a report off the client's own last-seen event would put a
        // mirror timestamp on a venue-sourced number.
        let ts_event = UnixNanos::from(state.ts_event);
        let ts_init = now_unix_nanos(self.sim);
        let reports = state
            .positions
            .iter()
            .filter(|position| {
                // Match the whole instrument id, venue included. The wire rows
                // carry only a symbol, so comparing symbols alone would let a
                // request scoped to BTCUSDT on some other venue match this
                // venue's BTCUSDT position - a filter the caller asked for and
                // did not get. Every row here is by construction a `MOGWAI` one.
                cmd.instrument_id.is_none_or(|id| {
                    id.venue == *MOGWAI_VENUE && symbol_from_instrument(id) == position.symbol
                })
            })
            .filter(|position| {
                // Every position the venue reports is a current open (nonzero)
                // one - the engine removes a symbol from its position map the
                // moment it goes flat - so a lookback-bounded `start` must not
                // hide a long-quiet resting position; reconciliation would
                // otherwise have to re-adopt it as external mid-run.
                // The time filter therefore only guards a defensive flat row.
                !position.quantity.is_zero() || in_time_range(ts_event, cmd.start, cmd.end)
            })
            .filter_map(|position| {
                let def = instrument_def(&self.instruments, &position.symbol)?;
                let quantity = convert::quantity(position.quantity.abs(), def.size_precision)
                    .map_err(|err| {
                        tracing::warn!(
                            symbol = %position.symbol,
                            error = %err,
                            "dropping position report: unrepresentable quantity"
                        );
                    })
                    .ok()?;
                let instrument_id = convert::instrument_id(&def)
                    .map_err(|err| {
                        tracing::warn!(
                            symbol = %position.symbol,
                            error = %err,
                            "dropping position report: unrepresentable instrument symbol"
                        );
                    })
                    .ok()?;
                Some(PositionStatusReport::new(
                    self.core.account_id,
                    instrument_id,
                    position_side(position.quantity),
                    quantity,
                    ts_event,
                    ts_init,
                    None,
                    position
                        .position_id
                        .as_deref()
                        .and_then(|id| PositionId::new_checked(id).ok()),
                    Some(position.avg_px),
                ))
            })
            .collect();
        Ok(reports)
    }

    /// Composes the three report generators into the mass status the live
    /// node's startup reconciliation consumes: open orders, their fills, and
    /// current positions, bounded by the caller's lookback.
    ///
    /// Overridden rather than left to the trait default for the clock. The
    /// default composes the same three generators (through the free function
    /// `nautilus_common::clients::execution::generate_mass_status`), but it
    /// stamps the mass status and computes the lookback from nautilus's
    /// realtime clock, which upstream documents as correct only for realtime
    /// clients; every timestamp this mirror holds lives on the venue's sim
    /// axis. The shape also differs on purpose: the default asks for every
    /// order report in the lookback and bounds fills by it, while this asks
    /// for open orders only and keeps every fill of an open order whatever its
    /// age, for the average-price reason given at the fill pass below. So
    /// calling the free function on the sim clock would change what is
    /// reconciled, not only who stamps it.
    ///
    /// `lookback_mins` maps to the same `start` bound the three generators
    /// already apply (each filters records by `ts_last`/`ts_event` within
    /// `[start, end]`), computed against sim-now because every mirrored
    /// timestamp lives on the venue's sim axis. `None` means unbounded.
    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        let ts_init = now_unix_nanos(self.sim);
        let start = lookback_mins.map(|mins| {
            UnixNanos::from(
                ts_init
                    .as_u64()
                    .saturating_sub(mins.saturating_mul(60 * crate::clock::NANOS_PER_SEC)),
            )
        });
        // Orders, fills and positions come from one fill-quiet bracket, not
        // three independent reads: a skew between them is void evidence to
        // nautilus (nautilus@0.70, see `mass_status_bracket`).
        let (order_reports, fill_history, position_reports) =
            self.mass_status_bracket(start).await?;
        let open_venue_order_ids: std::collections::HashSet<_> = order_reports
            .iter()
            .map(|report| report.venue_order_id)
            .collect();
        // The lookback is asked unbounded and narrowed here rather than being
        // pushed into the generator, for two reasons. An order report carries
        // no `avg_px`, so a partially filled open order can only be paired from
        // its own fills, including the ones older than the lookback - dropping
        // those makes the host reconcile a wrong average price. And a single
        // pass keeps every fill of an order in the venue's own chronological
        // order; appending the older ones after the recent ones would hand
        // nautilus a group it has to re-sort.
        let fill_reports: Vec<_> = self
            .fill_reports_from_snapshot(
                &fill_history,
                &GenerateFillReports::new(
                    UUID4::new(),
                    ts_init,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            )
            .into_iter()
            .filter(|report| {
                open_venue_order_ids.contains(&report.venue_order_id)
                    || in_time_range(report.ts_event, start, None)
            })
            .collect();

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *MOGWAI_VENUE,
            ts_init,
            None,
        );
        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        // No account snapshot rides mass status. Against nautilus 0.67 one did,
        // to repair the margin the node's startup `Portfolio::initialize_orders`
        // and `initialize_positions` cleared on a venue-reported margin
        // account. Since 0.68 both skip a cash or margin account whose
        // `calculate_account_state` is false (nautilus@0.70, the
        // `Portfolio` initializers' own doc comments), which every account the live
        // path builds from a venue `AccountState` is, so there is nothing to
        // repair. The reconciliation test
        // `startup_initializers_keep_the_venue_reported_margin` pins that
        // upstream behaviour; a pin that brings the clobber back fails there.
        Ok(Some(mass_status))
    }
}

impl MogwaiExecutionClient {
    /// Number of attempts `generate_mass_status` makes at a fill-quiet
    /// bracket before failing the mass status rather than publishing a skewed
    /// one. See `mass_status_bracket` for why the bracket exists.
    const MASS_STATUS_BRACKET_ATTEMPTS: usize = 8;

    /// The conversion half of `generate_fill_reports`, split out so mass status
    /// can convert the fill history its bracket already holds rather than
    /// asking the venue a fifth time.
    fn fill_reports_from_snapshot(
        &self,
        snapshot: &FillSnapshot,
        cmd: &GenerateFillReports,
    ) -> Vec<FillReport> {
        let ts_init = now_unix_nanos(self.sim);
        snapshot
            .fills
            .iter()
            .filter(|fill| {
                cmd.instrument_id
                    .is_none_or(|id| symbol_from_instrument(id) == fill.symbol)
            })
            .filter(|fill| {
                cmd.venue_order_id
                    .is_none_or(|id| fill.venue_order_id == id.as_str())
            })
            .filter(|fill| in_time_range(UnixNanos::from(fill.ts_event), cmd.start, cmd.end))
            .filter_map(|fill| {
                fill_report_from_wire(fill, &self.instruments, self.core.account_id, ts_init)
            })
            .collect()
    }

    /// One fill-quiet read of open orders, positions and the full fill
    /// history, for mass status.
    ///
    /// Mass status is reconciled by nautilus as an authoritative snapshot, and
    /// a snapshot whose order report states less cumulative quantity than its
    /// companion fills project is read as void evidence (nautilus@0.70,
    /// `generate_reconciliation_order_snapshot_events`, which voids through
    /// `create_reconciliation_fill_voids`): reconciliation emits an
    /// `OrderFillVoided` that reverses the excess out of the order and the
    /// position. The three venue reads are separate
    /// requests, so a fill booking between the order read and the fill read
    /// would hand nautilus exactly that shape for a fill that is genuine, and
    /// it would void it at startup. A fill between the fill read and the
    /// position read skews the other way, toward exposure nautilus explains
    /// with synthetic history. The venue never takes a fill back, so every
    /// void nautilus derived from such a skew would be false.
    ///
    /// The bracket reads fills, then orders, then positions, then fills again,
    /// and accepts only when the two fill reads name the same trades in the
    /// same order. The venue's fill store is append-only and unbounded, its
    /// query rows are scoped to the account (so a co-tenant connection's fills
    /// are inside the comparison), and a position quantity moves only through
    /// a booked fill - a liquidation is a venue order that books one; funding,
    /// expiry and settlement move cash, marks or the average, never the
    /// quantity. Equal reads therefore mean no cumulative filled quantity and
    /// no position quantity moved inside the window. A moved read retries,
    /// and a bracket that never goes quiet fails the mass status loudly
    /// rather than publishing evidence nautilus would void a real fill from.
    /// It does not freeze the other fields: a cancel, an amend, a mark or a
    /// settlement inside the window still lands, and none of them is void
    /// evidence.
    async fn mass_status_bracket(
        &self,
        start: Option<UnixNanos>,
    ) -> anyhow::Result<(
        Vec<OrderStatusReport>,
        FillSnapshot,
        Vec<PositionStatusReport>,
    )> {
        let query = self.venue_query();
        let trades = |snapshot: &FillSnapshot| {
            snapshot
                .fills
                .iter()
                .map(|fill| fill.trade_id.clone())
                .collect::<Vec<_>>()
        };
        // Every read failure propagates, and an `Err` here aborts `LiveNode`
        // startup rather than being logged past (nautilus@0.70, the startup
        // reconciliation loop's `Failed to get mass status` arm). No read is
        // retried: a reply lost to an armed `GoDark`, or held past the request
        // timeout by `DelayAcks`, is the query-timeout path that havoc-able
        // delivery exists to exercise, and the host owns what happens next.
        // The context names the stage only. It deliberately does not blame
        // havoc: an arm in this client's config may have expired, another
        // control-plane caller may have armed one this config never names, and
        // a dead socket, a failed account pull or bracket starvation fail here
        // just the same.
        for attempt in 1..=Self::MASS_STATUS_BRACKET_ATTEMPTS {
            let before = query
                .fill_history(None)
                .await
                .with_context(|| format!("mass status bracket {attempt}: opening fill read"))?;
            let order_reports = self
                .generate_order_status_reports(&GenerateOrderStatusReports::new(
                    UUID4::new(),
                    now_unix_nanos(self.sim),
                    true,
                    None,
                    start,
                    None,
                    None,
                    None,
                ))
                .await
                .with_context(|| format!("mass status bracket {attempt}: open-order read"))?;
            let position_reports = self
                .generate_position_status_reports(&GeneratePositionStatusReports::new(
                    UUID4::new(),
                    now_unix_nanos(self.sim),
                    None,
                    start,
                    None,
                    None,
                    None,
                ))
                .await
                .with_context(|| format!("mass status bracket {attempt}: position read"))?;
            let after = query
                .fill_history(None)
                .await
                .with_context(|| format!("mass status bracket {attempt}: closing fill read"))?;
            if trades(&before) == trades(&after) {
                return Ok((order_reports, after, position_reports));
            }
            tracing::warn!(
                attempt,
                before = before.fills.len(),
                after = after.fills.len(),
                "mass status bracket saw fills book mid-read; retrying"
            );
        }
        anyhow::bail!(
            "mass status: fills kept booking across {} bracket attempts; refusing a \
             skewed snapshot nautilus would read as void evidence",
            Self::MASS_STATUS_BRACKET_ATTEMPTS
        )
    }
}

#[derive(Debug, Clone)]
enum ExecWsCommand {
    Submit(mogwai_protocol::SubmitOrder),
    /// A whole linked group in one frame, which is the only way a bracket may
    /// reach this venue. Sending the legs as separate `Submit`s lets leg one
    /// fill before leg two is admitted - the `Ouo` shrink then adjusts a
    /// sibling that is not on the book, leg two arrives at full size, and the
    /// pair's aggregate fill is twice the bracket quantity. The venue refuses a
    /// linked bare `Submit` for exactly that reason, so this is not merely the
    /// preferred route, it is the route.
    SubmitGroup(Vec<mogwai_protocol::SubmitOrder>),
    /// `command_id` is the nautilus command's own id. It never reaches the
    /// wire - the venue protocol has no slot for it - and exists so a
    /// transport failure, which this adapter answers locally while still
    /// holding the command, can name the exact command it refuses (see
    /// `synthesize_transport_reject`).
    Cancel {
        client_order_id: String,
        command_id: UUID4,
    },
    Modify {
        client_order_id: String,
        command_id: UUID4,
        price: Option<Decimal>,
        quantity: Option<Decimal>,
        trigger_price: Option<Decimal>,
    },
    /// Venue-truth order status query (see `VenueQuery`): sent over the exec
    /// socket, correlated to its reply by `request_id`.
    QueryOrders {
        request_id: String,
        client_order_id: Option<String>,
        open_only: bool,
    },
    /// Venue-truth fill history query, the `QueryOrders` twin.
    QueryFills {
        request_id: String,
        client_order_id: Option<String>,
    },
}

/// Takes the command by reference and clones what the wire message needs,
/// because the lifecycle keeps the original until it has observed the frame
/// reach the socket - that is what lets it report the command back if the
/// socket dies first. The clone is one order's worth of `String`s and
/// `Decimal`s, on the order-entry path rather than the tick path.
fn exec_command_to_client_message(cmd: &ExecWsCommand) -> Command {
    match cmd {
        ExecWsCommand::Submit(order) => Command::SubmitOrder(order.clone()),
        ExecWsCommand::SubmitGroup(orders) => Command::SubmitOrderGroup {
            orders: orders.clone(),
        },
        ExecWsCommand::Cancel {
            client_order_id, ..
        } => Command::CancelOrder {
            client_order_id: client_order_id.clone(),
        },
        ExecWsCommand::Modify {
            client_order_id,
            command_id: _,
            price,
            quantity,
            trigger_price,
        } => Command::ModifyOrder {
            client_order_id: client_order_id.clone(),
            price: *price,
            quantity: *quantity,
            trigger_price: *trigger_price,
        },
        ExecWsCommand::QueryOrders {
            request_id,
            client_order_id,
            open_only,
        } => Command::QueryOrders {
            request_id: request_id.clone(),
            client_order_id: client_order_id.clone(),
            open_only: *open_only,
        },
        ExecWsCommand::QueryFills {
            request_id,
            client_order_id,
        } => Command::QueryFills {
            request_id: request_id.clone(),
            client_order_id: client_order_id.clone(),
        },
    }
}

/// Maps a transport-level failure (the command's frame never reached the
/// venue: the WS command channel was gone, or the writer was aborted before it
/// sent) onto the `VenueMessage` shape `handle_exec_message` already knows how
/// to turn into a nautilus event. Only valid for `Submit`: a failed `Cancel` or
/// `Modify` is not an order rejection (the order is still live, or its fate is
/// simply unknown), and its refusal must name the exact command it answers, which
/// a `VenueMessage` has no slot for - both are emitted directly by
/// `synthesize_transport_reject`.
fn reject_for(cmd: &ExecWsCommand, err: &anyhow::Error, sim: SimClock) -> VenueMessage {
    let reason = err.to_string();
    let ts_event = now_unix_nanos(sim).as_u64();
    match cmd {
        ExecWsCommand::Submit(order) => VenueMessage::OrderRejected {
            client_order_id: order.client_order_id.clone(),
            reason,
            ts_event,
        },
        ExecWsCommand::Cancel {
            client_order_id, ..
        }
        | ExecWsCommand::Modify {
            client_order_id, ..
        } => unreachable!(
            "cancel and modify transport failures are emitted directly by \
             synthesize_transport_reject, not reject_for \
             (client_order_id={client_order_id})"
        ),
        ExecWsCommand::SubmitGroup(_) => unreachable!(
            "a group's transport failure rejects every leg and is handled in \
             synthesize_transport_reject, which cannot be expressed as one frame"
        ),
        ExecWsCommand::QueryOrders { .. } | ExecWsCommand::QueryFills { .. } => unreachable!(
            "queries never pass through dispatch_order; their transport \
             failures surface as errors from VenueQuery itself"
        ),
    }
}

/// Where an `OrderRejected` came from, which decides how much of the mirror it
/// is allowed to close.
///
/// The two origins carry different evidence. A `Venue` rejection is the venue's
/// own verdict, arriving over the wire or as an `AdmissionRejected` the venue
/// sent: whatever it says about the order is true, and the only question left is
/// whether nautilus's order state machine can express it. A `LocalTransport`
/// rejection is synthesized here for a command whose frame we believe never
/// left - and that belief is a guess, not a fact. `run_ws_connection`'s receipt
/// book documents the ambiguous window in as many words: bytes can reach the
/// venue before the writer task is aborted, and the retained receipt is reported
/// undelivered anyway.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RejectOrigin {
    Venue,
    LocalTransport,
}

/// The mirror statuses from which a submit rejection may be applied, given
/// where the rejection came from.
///
/// This is deliberately an enumeration rather than `!status.is_closed()`. The
/// two sets are not the same, and reading the negation as "safe" is how the
/// regression this replaced shipped:
///
/// - Against nautilus's own state machine (`OrderStatus::transition` in
///   `model/src/orders/mod.rs` of the pinned release), `OrderEventAny::Rejected`
///   has an arm from exactly `Initialized`, `Submitted`, `Accepted`,
///   `Triggered`, `PendingUpdate` and `PendingCancel`. `PartiallyFilled`,
///   `Emulated` and `Released` are all open by `is_closed`, and every one of
///   them answers `InvalidStateTransition`. So the old predicate admitted three
///   statuses whose event nautilus would refuse and whose mirror row it would
///   close anyway - a regression the mirror could not heal, since the mirror is
///   the reconciliation truth source.
/// - `Accepted` and `Triggered` stay in the `Venue` set on purpose, and this is
///   not an oversight to be tightened later. `mogwai_engine`'s `orders.rs`
///   genuinely rejects a resting order after acceptance: a post-only stop-limit
///   that becomes marketable is closed with `OrderRejected` at that moment.
///   Nautilus's own table marks the same arm "StopLimit order". Dropping those
///   would discard a real verdict.
/// - A `LocalTransport` rejection admits only `Initialized` and `Submitted` -
///   the statuses in which the venue has confirmed nothing about the order. If
///   the mirror has seen an accept, a trigger, a partial fill or a pending
///   amendment, the venue demonstrably received the submit, so "the frame never
///   left" is already known to be false and the synthesized rejection is the
///   wrong half of the ambiguous window. Refusing it leaves the order where the
///   venue's own events put it, which is the truth.
const fn admits_submit_rejection(status: OrderStatus, origin: RejectOrigin) -> bool {
    match origin {
        RejectOrigin::Venue => matches!(
            status,
            OrderStatus::Initialized
                | OrderStatus::Submitted
                | OrderStatus::Accepted
                | OrderStatus::Triggered
                | OrderStatus::PendingUpdate
                | OrderStatus::PendingCancel
        ),
        RejectOrigin::LocalTransport => {
            matches!(status, OrderStatus::Initialized | OrderStatus::Submitted)
        }
    }
}

/// The prefix a retryable venue refusal's reason carries, so a consumer can
/// tell backpressure from a business rejection without reading prose.
///
/// This exists because nautilus's `OrderRejected` has one free field - the
/// reason string - and both kinds of refusal arrive through it. Without a
/// marker a consumer's only lever is matching the venue's own sentence, which
/// makes its quarantine path's safety depend on wording nobody promised to
/// keep. This is that promise: a public constant, prepended by this adapter and
/// pinned by a test, so a consumer matches an identifier rather than a phrase.
///
/// What it means is exactly what the wire's `retryable` says: the venue was
/// full, not that it said no, and the same command sent later could succeed. It
/// says nothing about whether retrying is wise - that is the consumer's
/// judgement, and a consumer that prefers to stop when the venue said no is
/// still right to. Absent the prefix, a rejection is terminal and must be
/// treated as such.
///
/// Chosen to be unmistakable in a reason string and safe to match on a plain
/// `starts_with`.
pub const RETRYABLE_REJECT_PREFIX: &str = "[retryable] ";

/// Prepend [`RETRYABLE_REJECT_PREFIX`] to a refusal the venue called retryable,
/// leaving the venue's own reason after it so an operator reading logs still
/// learns which refusal it was.
fn mark_retryable(reason: &str, retryable: bool) -> String {
    if retryable {
        format!("{RETRYABLE_REJECT_PREFIX}{reason}")
    } else {
        reason.to_owned()
    }
}

/// The `order_list_id` a dispatched group is remembered under: any leg's link,
/// not leg 0's.
///
/// A nautilus order list need not link every member, so a list whose first leg
/// carries no link but whose later legs do is a perfectly ordinary shape. This
/// used to read `orders.first()` alone, which left such a list unremembered -
/// and an `AdmissionSubject::SubmitGroup` refusal for it then attributed to no
/// leg at all, so every member sat waiting on an answer the venue had already
/// given. A group is admitted or refused whole and its members share one list
/// id, so the first link that exists is the group's id whichever leg carries it.
fn group_id_of<'a>(links: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    links.into_iter().flatten().next().map(ToOwned::to_owned)
}

/// Reports a command the websocket accepted and never wrote - see
/// `lifecycle::run_ws_connection`'s `on_undelivered`.
///
/// An `Ok` from the command channel means queued, not sent, so a socket that
/// dies with frames still in the writer's queue swallows them: the order side
/// wedges in `Submitted`/`PendingUpdate` with no terminal event, and a query's
/// caller waits out its whole timeout for a reply nobody will ever send.
///
/// Order commands take the same synthesized reject as any other transport
/// failure. Queries cannot: `reject_for` has no shape for them, and the right
/// report is to retire the waiter, which drops its oneshot sender and makes
/// `await_reply` fail fast with "venue query abandoned" instead of parking for
/// the full request timeout. Retiring a slot that is already gone is a no-op,
/// which is what makes this safe to call for a query whose reply raced in.
fn report_undelivered_command(cmd: &ExecWsCommand, ctx: &ExecContext) {
    let err = anyhow::anyhow!(
        "the venue websocket closed before this command was written; it never reached the venue"
    );
    match cmd {
        ExecWsCommand::QueryOrders { request_id, .. } => {
            drop(
                lock_recover(&ctx.pending, "pending queries")
                    .orders
                    .remove(request_id),
            );
        }
        ExecWsCommand::QueryFills { request_id, .. } => {
            drop(
                lock_recover(&ctx.pending, "pending queries")
                    .fills
                    .remove(request_id),
            );
        }
        _ => synthesize_transport_reject(cmd, &err, ctx),
    }
}

/// Synthesizes the nautilus reject for a command whose transport failed before
/// the venue ever saw it - shared by `dispatch_order`'s send failure and the
/// reader's undelivered-command report. A failed `Cancel` or `Modify` is
/// reported as a `CancelRejected`/`ModifyRejected` (the order is still live, or
/// its fate is simply unknown, not dead), leaving the mirrored status untouched,
/// so nautilus restores the order out of `PendingCancel`/`PendingUpdate`; a
/// failed `Submit` is reported as an `OrderRejected` so the order reaches a
/// terminal state instead of wedging in `Submitted`. All of them bypass the
/// per-dispatch `HavocFilter` by design: the failure is purely local and never
/// traveled the wire, so there is nothing for the venue-havoc pipeline to model,
/// and routing a reject through a `drop_prob` draw could discard it entirely,
/// leaving nautilus and the mirror stuck forever.
///
/// The cancel and modify refusals carry the refused command's own id as
/// `causation_id`, because here - unlike for a venue answer - the adapter holds
/// the command. That id is what lets the refusal retire exactly that command
/// (nautilus@0.70): the order FSM (`command_refused`) removes only the
/// matching pending command, and the live execution manager
/// (`observe_order_event`) clears only that command's inflight tracking. With
/// `None` both fall back to clearing every pending command of the kind and the
/// order's whole inflight check, so a still-pending sibling command would lose
/// its recovery. A refusal whose id is no longer pending (an earlier
/// uncorrelated answer already cleared it) correctly leaves the order alone.
///
/// The submit rejection carries `RejectOrigin::LocalTransport`, which is what
/// keeps "the frame never left" from overruling evidence that it did. The
/// receipt book's window is ambiguous by construction - the bytes may have
/// reached the venue before the writer was aborted - so a mirror row that has
/// already seen an accept, a trigger, a partial fill or a pending amendment is
/// proof the submit landed, and the synthesized rejection is refused there
/// rather than closing an order the venue still owns. What remains wedged in
/// that case is nothing: the order is live at the venue and its own events
/// resolve it.
fn synthesize_transport_reject(cmd: &ExecWsCommand, err: &anyhow::Error, ctx: &ExecContext) {
    if let ExecWsCommand::Cancel {
        client_order_id,
        command_id,
    } = cmd
    {
        if let Some(client_order_id) = wire_client_order_id(client_order_id) {
            emit_cancel_rejected(
                client_order_id,
                None,
                err.to_string(),
                now_unix_nanos(ctx.sim),
                Some(*command_id),
                ctx,
            );
        }
    } else if let ExecWsCommand::Modify {
        client_order_id,
        command_id,
        ..
    } = cmd
    {
        if let Some(client_order_id) = wire_client_order_id(client_order_id) {
            emit_modify_rejected(
                client_order_id,
                None,
                err.to_string(),
                now_unix_nanos(ctx.sim),
                Some(*command_id),
                ctx,
            );
        }
    } else if let ExecWsCommand::SubmitGroup(orders) = cmd {
        // Every leg, because the frame carrying them all never left. A group is
        // dispatched as one send, so its transport failure is one failure with
        // as many wedged orders as it had members, and rejecting one would
        // leave the rest in `Submitted` forever.
        let ts_event = now_unix_nanos(ctx.sim).as_u64();
        for order in orders {
            handle_exec_message_from(
                VenueMessage::OrderRejected {
                    client_order_id: order.client_order_id.clone(),
                    reason: err.to_string(),
                    ts_event,
                },
                ctx,
                RejectOrigin::LocalTransport,
            );
        }
    } else {
        handle_exec_message_from(
            reject_for(cmd, err, ctx.sim),
            ctx,
            RejectOrigin::LocalTransport,
        );
    }
}

/// Reports a rejected `Cancel` as a nautilus `OrderCancelRejected` without
/// touching the mirrored order's status. Serves both origins:
///
/// - a `Cancel` that failed at transport (its frame never reached the
///   venue): `ts_event` is sim-now and `wire_venue_order_id` is `None`, and
/// - a venue-originated `VenueMessage::OrderCancelRejected` (the engine could
///   not honor the cancel): `ts_event` is the venue's stamp and the wire may
///   name the venue id.
///
/// Unlike a submit rejection, a failed cancel does not mean the order is dead:
/// nautilus's own order FSM accepts `CancelRejected` on every live status and
/// keeps the order where it is (see `orders/mod.rs`): from `PendingCancel` it
/// restores the status held before the cancel was requested, and from
/// `Submitted`, `Accepted`, `Triggered`, `PartiallyFilled` and `PendingUpdate`
/// it leaves the status unchanged, which is the case that matters when a
/// cancel rejection arrives for an order no pending cancel was recorded
/// against. The mirror likewise leaves `record.status` untouched - the order
/// is still whatever it was (Accepted, PartiallyFilled, ...) before the cancel
/// was attempted. A terminal order has no such transition, so a cancel
/// rejection for one is refused by nautilus's FSM rather than applied; this
/// function does not filter on that, and the venue sends one for a target
/// already filled, canceled or expired. The same holds for `ModifyRejected`,
/// which the FSM accepts from the same live statuses plus `PendingCancel`
/// (leaving a pending cancel in flight and amended terms intact). The emitted
/// venue id prefers the wire value and
/// falls back to the mirror's, so a wire `None` on a known order still carries
/// the id the adapter already holds.
fn emit_cancel_rejected(
    client_order_id: ClientOrderId,
    wire_venue_order_id: Option<VenueOrderId>,
    reason: String,
    ts_event: UnixNanos,
    causation_id: Option<UUID4>,
    ctx: &ExecContext,
) {
    let Some(record) = order_record(&ctx.state, client_order_id) else {
        // Same limitation as the OrderRejected and OrderModifyRejected arms:
        // the mirror lacks the order, so we have no real strategy_id/
        // instrument_id, and a placeholder would be silently dropped by
        // nautilus `Order.apply` strategy-id validation. Make the drop
        // visible rather than silent.
        tracing::warn!(
            order = %client_order_id,
            reason = %reason,
            "cancel rejected for an order the mirror does not know; \
             reject not surfaced to nautilus"
        );
        return;
    };
    let mut event = OrderCancelRejected::new(
        ctx.trader_id,
        record.strategy_id,
        record.instrument_id,
        client_order_id,
        reason.into(),
        UUID4::new(),
        ts_event,
        now_unix_nanos(ctx.sim),
        false,
        wire_venue_order_id.or(record.venue_order_id),
        Some(ctx.account_id),
    );
    event.causation_id = causation_id;
    ctx.emit(|e| e.send_order_event(OrderEventAny::CancelRejected(event)));
}

/// Reports a rejected `Modify` as a nautilus `OrderModifyRejected`, the
/// `emit_cancel_rejected` twin, serving the venue's refusal and the local
/// transport failure alike.
///
/// The emitted venue id prefers the wire value and falls back to the mirror's:
/// the engine omits the venue id for an order that has gone terminal even
/// though the id is known, so a known order's modify-reject would otherwise
/// reach nautilus with no venue id where the equivalent cancel-reject carries
/// one.
///
/// `causation_id` is `Some` only where the adapter holds the refused command,
/// which is the transport failure; see `synthesize_transport_reject` for why a
/// guessed id would be worse than none.
fn emit_modify_rejected(
    client_order_id: ClientOrderId,
    wire_venue_order_id: Option<VenueOrderId>,
    reason: String,
    ts_event: UnixNanos,
    causation_id: Option<UUID4>,
    ctx: &ExecContext,
) {
    let Some(record) = order_record(&ctx.state, client_order_id) else {
        // Same limitation as the OrderRejected arm: the mirror lacks the
        // order, so we have no real strategy_id/instrument_id, and a
        // placeholder would be silently dropped by nautilus `Order.apply`
        // strategy-id validation. The `venue_order_id: None` case (protocol's
        // explicit "id unknown to venue") is exactly when surfacing this
        // matters most, but doing so correctly needs a non-mirror order source
        // (a design change). Make the drop visible rather than silent.
        tracing::warn!(
            order = %client_order_id,
            venue_order_id = ?wire_venue_order_id,
            reason = %reason,
            "modify rejected for an order the mirror does not know; \
             reject not surfaced to nautilus"
        );
        return;
    };
    let mut event = OrderModifyRejected::new(
        ctx.trader_id,
        record.strategy_id,
        record.instrument_id,
        client_order_id,
        reason.into(),
        UUID4::new(),
        ts_event,
        now_unix_nanos(ctx.sim),
        false,
        wire_venue_order_id.or(record.venue_order_id),
        Some(ctx.account_id),
    );
    event.causation_id = causation_id;
    ctx.emit(|e| e.send_order_event(OrderEventAny::ModifyRejected(event)));
}

#[derive(Clone)]
struct ExecContext {
    emitter: ExecutionEventEmitter,
    state: Arc<Mutex<ExecState>>,
    instruments: Arc<Mutex<HashMap<Symbol, InstrumentDef>>>,
    /// Shared with `MogwaiExecutionClient.pending`: the WS reader resolves
    /// venue-truth query waiters here as snapshot replies land.
    pending: Arc<Mutex<PendingQueries>>,
    trader_id: nautilus_model::identifiers::TraderId,
    account_id: AccountId,
    account_type: nautilus_model::enums::AccountType,
    sim: SimClock,
    /// The transport generation this context owns, if it owns one.
    ///
    /// `Some(n)` for a context built while generation `n` was live - every
    /// transport context, and any command-path context raised during a
    /// connection. `None` for a command-path context built when no generation
    /// was live, which is a client that has not connected yet or has been
    /// stopped.
    ///
    /// Ownership, not thread of origin, is what the guard turns on. A context
    /// that owns a generation may emit only while that generation is still the
    /// live one, and is the only kind that may retire it. A context that owns
    /// none may still speak - a stopped client synthesizing a transport reject
    /// has something true to say and that contract requires it to be said - but it has no
    /// generation to retire and must not touch the reader's flag.
    epoch: Option<u64>,
    /// The client's live generation. See `MogwaiExecutionClient::generation`.
    generation: Arc<AtomicU64>,
    /// The client's sink witness. See `MogwaiExecutionClient::sink`.
    sink: Arc<Mutex<Option<EventSender<ExecutionEvent>>>>,
    /// Raised by `emit` when this context observes its sink closed.
    sink_dead: Arc<AtomicBool>,
}

impl ExecContext {
    /// The one way this translator reaches nautilus.
    ///
    /// Three steps, in this order and for reasons that do not commute:
    ///
    /// 1. Refuse if this context is not the active generation. A task left over
    ///    from a retired connection would otherwise emit through an emitter
    ///    whose shared sender slot now points at a later runner, filing a dead
    ///    generation's events under a live one. Cancellation cannot cover this,
    ///    because aborting a task is asynchronous and the task is resident until
    ///    it is not.
    /// 2. Emit. The send itself stays infallible: `send_order_event` warns and
    ///    drops, and the fallible sibling would only answer whether this one
    ///    enqueue saw a live receiver - which is not the question. It also
    ///    cannot be used for account state without discarding the simulated
    ///    `ts_init`, so routing everything through the same infallible call and
    ///    the same witness keeps one rule rather than two.
    /// 3. Ask the witness whether the receiver is still there, and retire the
    ///    generation if it is not. Observing after the send rather than before
    ///    is deliberate: a check first would still race, and checking after
    ///    means the event that provoked the loss is the one that reveals it.
    ///
    /// The guarantee is therefore "sink closure observed at an emission
    /// boundary retires the generation", not continuous detection. A receiver
    /// that closes between two emissions is seen at the next one.
    /// Whether this context may still emit: it owns no generation, or the one
    /// it owns is live. Asked under the `ExecState` guard before an account
    /// snapshot moves the watermark, so a retired task's frame cannot advance
    /// it over a capture nautilus never received. `stop` retires the
    /// generation under that same guard, which is what makes the answer hold
    /// until the emit. The one retirement outside it is sink loss observed by
    /// some other emit; that ends the run, so a watermark it leaves advanced
    /// has nothing left to mislead.
    fn is_live(&self) -> bool {
        self.epoch
            .is_none_or(|epoch| self.generation.load(Ordering::Acquire) == epoch)
    }

    fn emit(&self, send: impl FnOnce(&ExecutionEventEmitter)) {
        let Some(epoch) = self.epoch else {
            // Owns no generation. It may speak - `dispatch_order` swallows a
            // send failure and returns `Ok` because the reject event is the
            // signal rather than the return value, and `ws_cmd` is
            // exactly `None` before a connection and after a stop, so gating
            // this would delete the only signal that contract has. What it may
            // not do is retire: there is no generation to retire, the reader is
            // already gone, and raising the flag here would contaminate the
            // next connection with a previous one's loss.
            send(&self.emitter);
            return;
        };
        if self.generation.load(Ordering::Acquire) != epoch {
            return;
        }
        send(&self.emitter);
        let closed = lock_recover(&self.sink, "exec sink witness")
            .as_ref()
            .is_some_and(EventSender::is_closed);
        if !closed {
            return;
        }
        // Clear the generation before raising the flag, so a late task refuses
        // on its own rather than being raced to a stop by the reader's teardown.
        // `compare_exchange` is what makes retirement happen exactly once: the
        // loser of a concurrent observation returns without logging.
        if self
            .generation
            .compare_exchange(epoch, NO_GENERATION, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.sink_dead.store(true, Ordering::Release);
            tracing::warn!(
                generation = epoch,
                "the nautilus execution event receiver is closed; retiring this transport \
                 generation. Events this connection already translated were dropped, and the \
                 venue is not the authority that can be asked for them again, so this run \
                 cannot be made whole and is over"
            );
        }
    }
}

#[derive(Debug, Default)]
struct ExecState {
    orders: HashMap<ClientOrderId, OrderRecord>,
    /// Where the account row stands against the venue's own snapshot order:
    /// which ledger the live dial boarded, which ledger the host holds a whole
    /// view of, and the last capture of it that was applied. See
    /// [`AccountOrder`].
    ///
    /// There is deliberately no position mirror behind this watermark any more.
    /// One existed to serve `generate_position_status_reports`, and it was that
    /// generator's only reader; since the generator now pulls venue truth from
    /// `GET /account`, a adapter-side copy could only ever be a second, staler
    /// answer to a question the venue already answers - and mogwai's own
    /// `DropNextAccountUpdate` divergence exists to make exactly that copy
    /// wrong.
    account: AccountOrder,
    /// Which legs went out under which `order_list_id`, so a group refusal that
    /// names only the list can be answered per leg.
    ///
    /// Bounded and FIFO rather than a growing map: the entry is wanted for the
    /// round trip between a group's dispatch and the venue's answer, which is
    /// one command's worth of time, and a long forward run must not accumulate
    /// one row per bracket it ever sent. Losing an old row costs a refusal's
    /// legibility and nothing else - the `error` line still names the list.
    groups: std::collections::VecDeque<(String, Vec<ClientOrderId>)>,
    /// Map size at which the unbounded-growth `warn` next fires - see `prune`.
    /// Doubles each time it fires, so a genuinely large book says so once per
    /// doubling instead of once per insert.
    growth_warned_at: usize,
}

/// How many dispatched order groups are remembered for refusal attribution.
/// Generous for the in-flight window it actually covers, which is one round
/// trip, and small enough that the memory is a rounding error.
const REMEMBERED_GROUPS: usize = 64;

/// Tears down a connect that did not finish, including one its caller
/// cancelled by dropping the future - nautilus wraps execution connect in a
/// timeout, and a drop skips every explicit failure branch. Without it a
/// cancelled connect left the reader and writer running under a live
/// generation behind a pump that now discards every inbound frame: orders
/// still went out, and their events reached nobody.
struct UnfinishedConnect {
    generation: Arc<AtomicU64>,
    state: Arc<Mutex<ExecState>>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// The flag `is_connected` reads, which the dial raised before the
    /// account pull; lowered here because the aborted lifecycle task never
    /// reaches the teardown that would.
    connected: Arc<AtomicBool>,
    finished: bool,
}

impl Drop for UnfinishedConnect {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = lock_recover(&self.state, "exec state");
            self.generation.store(NO_GENERATION, Ordering::Release);
            // Nothing this connect recorded as held was confirmed to a
            // connect that succeeded; the next dial must ask again.
            state.account.established = None;
        }
        abort_tasks(&self.tasks);
        self.connected.store(false, Ordering::Release);
    }
}

/// The account row's position in the venue's snapshot order. Every field is
/// read and written under the `ExecState` guard, together with the emit, so
/// admission order and the order nautilus receives frames in agree.
#[derive(Debug, Default)]
struct AccountOrder {
    /// The ledger the live dial's upgrade response named, recorded by the
    /// lifecycle before that dial's first frame is read. `None` before any
    /// dial.
    bound: Option<String>,
    /// Bumped on every dial, so `connect` can tell that the dial it pulled
    /// against is still the one in use when its pull has been applied.
    dials: u64,
    /// Whether the dial `bound` names is still open: set when it boards,
    /// cleared when it drops. A connect confirming its pull against a dial
    /// that dropped and has not yet been replaced would otherwise pass the
    /// `dials` check.
    live: bool,
    /// The ledger the host holds a whole view of. Recorded at enqueue only for
    /// a whole replacement the configured account type is known to apply (see
    /// `host_applies`), and by `connect` when it observes its whole pull
    /// applied. Named on each dial's upgrade so the venue can offer a capture
    /// of a different ledger. `connect` clears it again if its pull is never
    /// observed applied.
    established: Option<String>,
    /// The latest capture handed to nautilus, whole or not: its ledger and
    /// revision. The ordering frontier, and nothing more - it moves at enqueue
    /// for every admitted frame, including a degraded one and one the host is
    /// predicted to refuse, because any of them may apply and an older capture
    /// arriving after it would then overwrite newer rows. What it does not
    /// claim is that the host holds a whole view; that is `established`.
    forwarded: Option<(String, u64)>,
    /// The last capture a `connect` saw nautilus actually apply, by its event
    /// id in the cache. The only thing a later connect may treat as already
    /// held when its own pull is refused as not newer.
    confirmed: Option<(String, u64)>,
    /// Every currency the host may hold a balance row for: the ones this
    /// adapter forwarded, and the ones `connect` found in the host's cache. A
    /// replacement carries a zero row for each it omits. Kept as a superset on
    /// purpose; a zero row for a currency the host has already zeroed is a
    /// no-op.
    currencies: std::collections::BTreeSet<String>,
    /// The latest `ts_event` handed to nautilus for this account, which a
    /// forwarded frame's stamp is floored at. Nautilus lets a completeness flag
    /// zero omitted currencies only on an event no older than the last one it
    /// applied, and the venue's stamps run on more than one clock, so a
    /// replacement stamped by the venue clock behind a boat-stamped push would
    /// otherwise degrade to an upsert. Seeded from the host's cache by
    /// `connect`, since the cache can be older than this adapter.
    ts_floor: UnixNanos,
}

/// How an admitted account snapshot is forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admitted {
    /// Some rows could not be represented: forwarded as an upsert. It moves
    /// the ordering frontier and establishes nothing.
    Degraded,
    /// A whole capture of the ledger the host already holds.
    Whole,
    /// A whole capture of a ledger the host holds no whole view of: forwarded
    /// with the completeness flag and zero rows for omitted currencies.
    Replacement,
}

impl ExecState {
    fn remember_group(&mut self, order_list_id: String, members: Vec<ClientOrderId>) {
        self.groups.retain(|(id, _)| id != &order_list_id);
        self.groups.push_back((order_list_id, members));
        while self.groups.len() > REMEMBERED_GROUPS {
            self.groups.pop_front();
        }
    }

    /// Decides an arriving account snapshot against the venue's snapshot order
    /// and moves the watermark. Returns `None` to refuse it, or how to forward
    /// it.
    ///
    /// Nautilus applies account states in arrival order, and its own
    /// `ts_event >= last` comparison decides only whether a completeness flag
    /// may zero omitted currencies - an older snapshot still upserts every row
    /// it carries. So an older snapshot delivered late by reorder or duplicate
    /// havoc would overwrite newer balances and stay wrong until the next
    /// fill-driven one, which may never come. Order is the capture's
    /// `SnapshotOrder`, never its stamp: a pull is stamped on the venue clock
    /// and a push on its boat's, and two different captures can share a stamp.
    ///
    /// The rules, each one a case the stamp got wrong:
    ///
    /// - A frame of any ledger but the one the live dial boarded is refused. A
    ///   retired dial's frames can still be in the pump, or flushed into it
    ///   from held havoc at disconnect, and a namespace never seen before says
    ///   nothing about succeeding the one applied - only the dial's upgrade
    ///   response names the ledger it was served on.
    /// - Within that ledger a revision at or below the last whole one applied
    ///   is refused. Equal is a duplicate, the same capture twice.
    /// - Ordering and establishment are two frontiers, kept apart. The
    ///   ordering frontier, `forwarded`, advances over every admitted frame:
    ///   a degraded one (a row `handle_account_state` could not represent was
    ///   dropped) and one the host is predicted to refuse alike, because
    ///   either may apply, and an older capture admitted after it would then
    ///   overwrite the rows it did carry - a rollback reorder havoc can
    ///   produce. The claim it makes is only "nothing older may follow this",
    ///   which every forwarded frame earns. The cost is accepted: an older
    ///   capture arriving late can no longer refresh a row the newer degraded
    ///   one dropped, which stays at whatever the host held, and a frame
    ///   queued behind a refused one is discarded until the next capture.
    /// - Establishment claims the host holds a whole view, so it is the
    ///   frontier rule's: it moves only over a whole frame whose application
    ///   is known. A whole snapshot of a ledger the host holds no whole view
    ///   of is a replacement: it carries nautilus's completeness flag and
    ///   zero rows for every currency the host may still hold, so a currency
    ///   only the old ledger had is cleared rather than left at its old
    ///   value. It records the ledger as established only when `applies`
    ///   says the host's account type takes it; otherwise the replacement
    ///   stays owed and the next dial asks for another capture. A degraded
    ///   frame is never a replacement, since a row it failed to convert would
    ///   be zeroed as though the venue had omitted it.
    fn admit_account_snapshot(
        &mut self,
        order: Option<&mogwai_protocol::SnapshotOrder>,
        whole: bool,
        applies: bool,
    ) -> Option<Admitted> {
        let Some(order) = order else {
            tracing::warn!(
                "dropping an account snapshot that names no ledger: only a preview of an unopened \
                 account carries none, and a bound socket's account is always opened"
            );
            return None;
        };
        if self.account.bound.as_deref() != Some(order.ledger.as_str()) {
            tracing::warn!(
                ledger = %order.ledger,
                bound = ?self.account.bound,
                "dropping an account snapshot of a ledger this connection is not bound to"
            );
            return None;
        }
        if let Some((ledger, revision)) = &self.account.forwarded
            && ledger == &order.ledger
            && order.revision <= *revision
        {
            tracing::warn!(
                revision = order.revision,
                last_forwarded = revision,
                "dropping stale account snapshot: not newer than the last forwarded one"
            );
            return None;
        }
        self.account.forwarded = Some((order.ledger.clone(), order.revision));
        if !whole {
            return Some(Admitted::Degraded);
        }
        if self.account.established.as_deref() == Some(order.ledger.as_str()) {
            return Some(Admitted::Whole);
        }
        if applies {
            self.account.established = Some(order.ledger.clone());
        }
        Some(Admitted::Replacement)
    }

    /// The group's legs, left in place.
    ///
    /// This used to remove the entry, which made a duplicated refusal
    /// unattributable - and duplicates are not hypothetical here,
    /// `duplicate_prob` exists to produce them. The first copy consumed the row
    /// and rejected every leg; the second found nothing and took the "cannot
    /// attribute" error path, which reads exactly like a real attribution
    /// failure.
    ///
    /// Leaving the row costs nothing: the ring is already bounded by
    /// `REMEMBERED_GROUPS` and a re-submitted list id is replaced by
    /// `remember_group`, so removal was an early free rather than the bound.
    /// The duplicate rejection it now permits is absorbed by
    /// `admits_submit_rejection`, which `handle_exec_message_from`'s
    /// `OrderRejected` arm consults: `Rejected` is not in either origin's
    /// admitted set, so the second copy leaves the record alone and emits
    /// nothing - which is where a duplicate belongs, rather than in an error
    /// log.
    fn peek_group(&self, order_list_id: &str) -> Option<Vec<ClientOrderId>> {
        self.groups
            .iter()
            .find(|(id, _)| id == order_list_id)
            .map(|(_, members)| members.clone())
    }
}

/// Cap on retained terminal order records. Open orders are never pruned (they
/// are live reconciliation truth); only closed records beyond this many are
/// dropped, oldest-by-`ts_last` first, so a long forward run cannot
/// accumulate terminal orders without bound. (The mirror once kept an
/// append-only fill Vec with its own cap; fill reports now come from the
/// venue-truth `QueryFills`, so no fill store remains to bound.)
const MAX_TERMINAL_ORDERS: usize = 10_000;

impl ExecState {
    /// Prunes the oldest terminal order records past `MAX_TERMINAL_ORDERS`.
    /// Called after each mirror mutation that can grow the map (a submit
    /// insert), and does real work only when the cap is exceeded.
    ///
    /// This does not bound the map, and the note that said it did was
    /// wrong. Open orders are never pruned, because they are live
    /// reconciliation truth and an adapter that forgot one would report a
    /// standing order as unknown - a strictly worse failure than memory. So a
    /// run that accumulates open (or permanently-`Submitted`) records grows
    /// linearly no matter what this function does, and the only honest
    /// response is to say so where an operator can see it. That is the `warn`
    /// below, raised on each doubling past the cap rather than per insert.
    ///
    /// The main source of permanent `Submitted` strays was a command the
    /// socket swallowed without a terminal event, which
    /// `lifecycle::run_ws_connection`'s undelivered report now closes: those
    /// records reach `Rejected` and become prunable. What remains is genuinely
    /// open orders, which is a strategy's business and not a leak.
    fn prune(&mut self) {
        if self.orders.len() > self.growth_warned_at.max(MAX_TERMINAL_ORDERS) {
            self.growth_warned_at = self.orders.len().saturating_mul(2);
            let open = self
                .orders
                .values()
                .filter(|record| !record.status.is_closed())
                .count();
            tracing::warn!(
                orders = self.orders.len(),
                open,
                cap = MAX_TERMINAL_ORDERS,
                "the execution mirror holds more orders than the terminal-record cap and most \
                 cannot be pruned; open records are live reconciliation truth and are never \
                 dropped, so this map grows with the number of orders left open"
            );
        }
        self.prune_terminal();
    }

    fn prune_terminal(&mut self) {
        // Cheap length gate before the O(n) terminal scan: the terminal count
        // cannot exceed the cap unless the whole map does, so this keeps prune
        // O(1) on the hot submit/fill paths until the mirror genuinely grows
        // large.
        if self.orders.len() <= MAX_TERMINAL_ORDERS {
            return;
        }
        let terminal = self
            .orders
            .values()
            .filter(|record| record.status.is_closed())
            .count();
        if terminal > MAX_TERMINAL_ORDERS {
            let excess = terminal - MAX_TERMINAL_ORDERS;
            let mut terminal_ids: Vec<(ClientOrderId, UnixNanos)> = self
                .orders
                .iter()
                .filter(|(_, record)| record.status.is_closed())
                .map(|(id, record)| (*id, record.ts_last))
                .collect();
            terminal_ids.sort_by_key(|(_, ts_last)| *ts_last);
            for (id, _) in terminal_ids.into_iter().take(excess) {
                self.orders.remove(&id);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct OrderRecord {
    strategy_id: nautilus_model::identifiers::StrategyId,
    instrument_id: InstrumentId,
    order_side: OrderSide,
    order_type: OrderType,
    /// The order's `OrderInitialized.quote_quantity`, which every `OrderUpdated`
    /// built for it restates: nautilus assigns the event's flag to the cached
    /// order, so a literal `false` there would clear it on the first amend ack.
    /// Only an inverse ever carries `true` this far (`wire_submit` refuses the
    /// rest), and the wire has no denomination flag to recover it from, so the
    /// mirror is where it survives.
    quote_quantity: bool,
    status: OrderStatus,
    venue_order_id: Option<VenueOrderId>,
    ts_last: UnixNanos,
    /// `trade_id`s already applied to this order's reconciliation mirror. The
    /// duplicate-fill divergence (`DuplicateNextFill`) and client-side
    /// `duplicate_prob` deliberately deliver the same `OrderFilled` twice; the
    /// duplicate wire event is forwarded downstream (the intended divergence),
    /// but it must not double-apply to the mirror, so the second sighting of a
    /// `trade_id` skips the mirror status mutation.
    seen_trades: std::collections::HashSet<TradeId>,
}

/// Applies a venue-originated message to the mirror and to nautilus.
///
/// Every caller but `synthesize_transport_reject` is holding something the venue
/// actually sent, so this is the ordinary entry point;
/// `handle_exec_message_from` is the one that takes a different origin.
fn handle_exec_message(msg: VenueMessage, ctx: &ExecContext) {
    handle_exec_message_from(msg, ctx, RejectOrigin::Venue);
}

fn handle_exec_message_from(msg: VenueMessage, ctx: &ExecContext, reject_origin: RejectOrigin) {
    match msg {
        VenueMessage::OrderTriggered { client_order_id, venue_order_id, ts_event } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else { return; };
            let Some(venue_order_id) = wire_venue_order_id(&venue_order_id) else { return; };
            // The wire message is a real venue transition for every conditional,
            // but nautilus restricts the `Triggered` lifecycle state to the
            // limit-on-trigger types (its `TRIGGERABLE_ORDER_TYPES`): a
            // market-on-trigger order executes the instant it triggers and has
            // no intermediate state, so applying `OrderTriggered` to one
            // returns `InvalidOrderEvent` and logs an error-level line on
            // every normal stop-out. This adapter is the translation boundary, so those
            // three types consume the message with the mirror untouched -
            // status and ts_last both, since the fill or cancel arriving at
            // the same instant advances them through an event nautilus
            // accepts. The match is exhaustive over the wire enum on purpose:
            // a future order type must decide its side here rather than fall
            // through a permissive arm.
            let triggerable = match with_order_record(&ctx.state, client_order_id, |record| record.order_type) {
                Some(
                    OrderType::StopLimit | OrderType::LimitIfTouched | OrderType::TrailingStopLimit,
                ) => true,
                Some(
                    OrderType::StopMarket
                    | OrderType::MarketIfTouched
                    | OrderType::TrailingStopMarket,
                ) => false,
                Some(OrderType::Market | OrderType::Limit | OrderType::MarketToLimit) => {
                    tracing::warn!(%client_order_id, "dropping trigger for a non-conditional order type");
                    return;
                }
                None => return,
            };
            if !triggerable {
                tracing::debug!(%client_order_id, "suppressing trigger for a market-on-trigger type: nautilus has no TRIGGERED state for it");
                return;
            }
            let Some((record, stale)) = with_order_record(&ctx.state, client_order_id, |record| {
                let stale = record.status.is_closed();
                if !stale { record.status = OrderStatus::Triggered; record.ts_last = UnixNanos::from(ts_event); }
                (record.clone(), stale)
            }) else { return; };
            if stale { tracing::warn!(%client_order_id, "dropping trigger for terminal order"); return; }
            let event = OrderTriggered::new(ctx.trader_id, record.strategy_id, record.instrument_id,
                client_order_id, UUID4::new(), UnixNanos::from(ts_event), now_unix_nanos(ctx.sim),
                false, Some(venue_order_id), Some(ctx.account_id));
            ctx.emit(|e| e.send_order_event(OrderEventAny::Triggered(event)));
        }
        VenueMessage::OrderAccepted {
            client_order_id,
            venue_order_id,
            ts_event,
        } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            let Some(venue_order_id) = wire_venue_order_id(&venue_order_id) else {
                return;
            };
            let Some((record, stale)) = with_order_record(&ctx.state, client_order_id, |record| {
                // Terminal-state guard: reorder/duplicate havoc can deliver this
                // Accepted after the fill or cancel that ended the order (the
                // engine emits Accepted and Filled adjacently for immediate
                // fills - exactly the pair a reorder transposes). Nautilus's own
                // order FSM has no terminal-to-Accepted arm, and this mirror is
                // the reconciliation truth source, so it must be at least as
                // strict: never regress a terminal record. The wire event is
                // still forwarded below (the intended divergence, matching the
                // duplicate-fill discipline); only the mirror mutation is
                // skipped.
                let stale = record.status.is_closed();
                if !stale {
                    record.status = OrderStatus::Accepted;
                    record.venue_order_id = Some(venue_order_id);
                    // Forward-only, matching the fill handler (F11): a non-terminal
                    // Accepted reordered behind an event that already advanced the
                    // record must not walk ts_last backward and perturb the
                    // in_time_range report filtering.
                    record.ts_last = record.ts_last.max(UnixNanos::from(ts_event));
                }
                (record.clone(), stale)
            }) else {
                // Same limitation as the reject arms: the mirror lacks the
                // order (e.g. an event arriving after reset() cleared it), so
                // there is no real strategy_id/instrument_id to emit with. Make
                // the drop visible instead of silent.
                tracing::warn!(
                    order = %client_order_id,
                    venue_order_id = %venue_order_id,
                    "order accepted for an order the mirror does not know; \
                     event not surfaced to nautilus"
                );
                return;
            };
            if stale {
                tracing::warn!(
                    order = %client_order_id,
                    status = ?record.status,
                    "accepted event for a terminal mirror record; keeping the \
                     terminal status (reordered or duplicated event)"
                );
            }
            let event = OrderAccepted::new(
                ctx.trader_id,
                record.strategy_id,
                record.instrument_id,
                client_order_id,
                venue_order_id,
                ctx.account_id,
                UUID4::new(),
                UnixNanos::from(ts_event),
                now_unix_nanos(ctx.sim),
                false,
            );
            ctx.emit(|e| e.send_order_event(OrderEventAny::Accepted(event)));
        }
        VenueMessage::OrderRejected {
            client_order_id,
            reason,
            ts_event,
        } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            let Some((record, stale)) = with_order_record(&ctx.state, client_order_id, |record| {
                // Refusals can be synthesized by admission and transport paths,
                // and reorder havoc can put either behind a later lifecycle
                // event, so this rejection may well be describing an order the
                // mirror has already moved past. `admits_submit_rejection`
                // enumerates the statuses this rejection may close, per its
                // origin; everything else keeps the status it has and emits
                // nothing, because the mirror is the reconciliation truth
                // source and nautilus's own FSM would refuse the event anyway.
                let stale = !admits_submit_rejection(record.status, reject_origin);
                if !stale {
                    record.status = OrderStatus::Rejected;
                    record.ts_last = record.ts_last.max(UnixNanos::from(ts_event));
                }
                (record.clone(), stale)
            }) else {
                // The local mirror does not know this order, so we lack the
                // real strategy_id/instrument_id the emit requires. We cannot
                // synthesize them: nautilus `Order.apply` hard-validates the
                // event's strategy_id against the cached order and silently
                // drops the event on mismatch, so a placeholder would guarantee
                // the drop rather than surface the reject. Surfacing it
                // correctly would mean resolving the order from the nautilus
                // cache, which ExecContext does not hold - a design change, not
                // a local fix. For now make the drop visible instead of silent.
                tracing::warn!(
                    order = %client_order_id,
                    reason = %reason,
                    "order rejected for an order the mirror does not know; \
                     reject not surfaced to nautilus"
                );
                return;
            };
            if stale {
                tracing::warn!(
                    order = %client_order_id,
                    status = ?record.status,
                    origin = ?reject_origin,
                    "rejection refused by the mirror: this status does not admit \
                     a submit rejection from this origin; keeping it"
                );
                return;
            }
            let event = OrderRejected::new(
                ctx.trader_id,
                record.strategy_id,
                record.instrument_id,
                client_order_id,
                ctx.account_id,
                reason.into(),
                UUID4::new(),
                UnixNanos::from(ts_event),
                now_unix_nanos(ctx.sim),
                false,
                false,
            );
            ctx.emit(|e| e.send_order_event(OrderEventAny::Rejected(event)));
        }
        VenueMessage::OrderCanceled {
            client_order_id,
            venue_order_id,
            ts_event,
        } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            let Some(venue_order_id) = wire_venue_order_id(&venue_order_id) else {
                return;
            };
            let Some((record, stale)) = with_order_record(&ctx.state, client_order_id, |record| {
                // Terminal-state guard, same as the OrderAccepted arm: a
                // Canceled transposed behind the fill that actually ended the
                // order must not overwrite Filled (or a duplicate re-cancel an
                // already-terminal record). Forward the wire event, skip the
                // mirror regression.
                let stale = record.status.is_closed();
                if !stale {
                    record.status = OrderStatus::Canceled;
                    record.venue_order_id = Some(venue_order_id);
                    // Forward-only, matching the fill handler (F11).
                    record.ts_last = record.ts_last.max(UnixNanos::from(ts_event));
                }
                (record.clone(), stale)
            }) else {
                // Same limitation as the reject arms: no real strategy_id/
                // instrument_id to emit with. Make the drop visible.
                tracing::warn!(
                    order = %client_order_id,
                    venue_order_id = %venue_order_id,
                    "order canceled for an order the mirror does not know; \
                     event not surfaced to nautilus"
                );
                return;
            };
            if stale {
                tracing::warn!(
                    order = %client_order_id,
                    status = ?record.status,
                    "canceled event for a terminal mirror record; keeping the \
                     terminal status (reordered or duplicated event)"
                );
            }
            let event = OrderCanceled::new(
                ctx.trader_id,
                record.strategy_id,
                record.instrument_id,
                client_order_id,
                UUID4::new(),
                UnixNanos::from(ts_event),
                now_unix_nanos(ctx.sim),
                false,
                Some(venue_order_id),
                Some(ctx.account_id),
                None,
            );
            ctx.emit(|e| e.send_order_event(OrderEventAny::Canceled(event)));
        }
        // Deliberately a copy of the Canceled arm rather than a shared helper
        // over both: the two are the same shape carrying different facts, and the
        // pressure to fold them is what collapsed expiry into cancellation in
        // the first place. Everything below - the terminal-state guard, the
        // forward-only `ts_last`, the unknown-order warning - is the same
        // rule for the same reasons; only the status and the emitted event
        // differ.
        VenueMessage::OrderExpired {
            client_order_id,
            venue_order_id,
            ts_event,
        } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            let Some(venue_order_id) = wire_venue_order_id(&venue_order_id) else {
                return;
            };
            let Some((record, stale)) = with_order_record(&ctx.state, client_order_id, |record| {
                let stale = record.status.is_closed();
                if !stale {
                    record.status = OrderStatus::Expired;
                    record.venue_order_id = Some(venue_order_id);
                    record.ts_last = record.ts_last.max(UnixNanos::from(ts_event));
                }
                (record.clone(), stale)
            }) else {
                tracing::warn!(
                    order = %client_order_id,
                    venue_order_id = %venue_order_id,
                    "order expired for an order the mirror does not know; \
                     event not surfaced to nautilus"
                );
                return;
            };
            if stale {
                tracing::warn!(
                    order = %client_order_id,
                    status = ?record.status,
                    "expired event for a terminal mirror record; keeping the \
                     terminal status (reordered or duplicated event)"
                );
            }
            let event = OrderExpired::new(
                ctx.trader_id,
                record.strategy_id,
                record.instrument_id,
                client_order_id,
                UUID4::new(),
                UnixNanos::from(ts_event),
                now_unix_nanos(ctx.sim),
                false,
                Some(venue_order_id),
                Some(ctx.account_id),
            );
            ctx.emit(|e| e.send_order_event(OrderEventAny::Expired(event)));
        }
        VenueMessage::OrderUpdated {
            client_order_id,
            venue_order_id,
            quantity,
            price,
            trigger_price,
            leaves_qty,
            ts_event,
        } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            let Some(venue_order_id) = wire_venue_order_id(&venue_order_id) else {
                return;
            };
            let Some(known) = order_record(&ctx.state, client_order_id) else {
                // Same limitation as the reject arms: no real strategy_id/
                // instrument_id to emit with. Make the drop visible.
                tracing::warn!(
                    order = %client_order_id,
                    venue_order_id = %venue_order_id,
                    "order update for an order the mirror does not know; \
                     event not surfaced to nautilus"
                );
                return;
            };
            // Resolve the instrument before touching the mirror so a missing def
            // does not leave the mirror amended with no matching event emitted.
            let Some(def) = instrument_def(
                &ctx.instruments,
                &symbol_from_instrument(known.instrument_id),
            ) else {
                tracing::warn!(
                    order = %client_order_id,
                    instrument = %known.instrument_id,
                    "dropping order update: no instrument def (cache not seeded?)"
                );
                return;
            };
            // Convert the amend's quantity/price before touching the mirror,
            // same as the missing-def guard above: a hostile amend value that
            // cannot represent as nautilus Price/Quantity must not leave the
            // mirror amended with no event emitted, and must not panic the
            // exec task. Drop the amend with a warning instead.
            let updated_quantity = match convert::quantity(quantity, def.size_precision) {
                Ok(quantity) => quantity,
                Err(err) => {
                    tracing::warn!(
                        order = %client_order_id,
                        error = %err,
                        "dropping order update: unrepresentable quantity"
                    );
                    return;
                }
            };
            let updated_price = match price
                .map(|p| convert::price(p, def.price_precision))
                .transpose()
            {
                Ok(price) => price,
                Err(err) => {
                    tracing::warn!(
                        order = %client_order_id,
                        error = %err,
                        "dropping order update: unrepresentable price"
                    );
                    return;
                }
            };
            let updated_trigger_price = match trigger_price
                .map(|p| convert::price(p, def.price_precision))
                .transpose()
            {
                Ok(price) => price,
                Err(err) => {
                    tracing::warn!(order = %client_order_id, error = %err, "dropping order update: unrepresentable trigger price");
                    return;
                }
            };
            let Some((record, stale)) = with_order_record(&ctx.state, client_order_id, |record| {
                // Terminal-state guard, same as the OrderAccepted arm: an amend
                // ack reordered behind the order's terminal event must not
                // recompute a non-terminal status from leaves_qty (or rewrite
                // quantity/price on a record the venue has already closed).
                // Forward the wire event, skip the mirror mutation.
                let stale = record.status.is_closed();
                if !stale {
                    record.venue_order_id = Some(venue_order_id);
                    let filled_qty = (quantity - leaves_qty).max(Decimal::ZERO);
                    // An amend never reverses an in-progress fill: an order with a
                    // non-zero filled_qty stays `PartiallyFilled` (or flips to `Filled`
                    // when the amend leaves nothing outstanding) so the mirror does
                    // not report Accepted alongside a non-zero filled_qty.
                    record.status = if filled_qty.is_zero() {
                        if record.status == OrderStatus::Triggered { OrderStatus::Triggered } else { OrderStatus::Accepted }
                    } else if leaves_qty.is_zero() {
                        OrderStatus::Filled
                    } else {
                        OrderStatus::PartiallyFilled
                    };
                    // Forward-only, matching the fill handler (F11): a non-terminal
                    // amend ack reordered behind a later event must not walk
                    // ts_last backward.
                    record.ts_last = record.ts_last.max(UnixNanos::from(ts_event));
                }
                (record.clone(), stale)
            }) else {
                return;
            };
            if stale {
                tracing::warn!(
                    order = %client_order_id,
                    status = ?record.status,
                    "update event for a terminal mirror record; keeping the \
                     terminal status (reordered or duplicated event)"
                );
            }
            // Venue answers - this update and the venue's modify and cancel
            // refusals - carry no causation id, because the wire names no
            // command: the protocol's Cancel and Modify have no command id for
            // the venue to echo. An uncorrelated update or
            // refusal therefore clears every pending command of its kind on the
            // order and the order's whole inflight check in the live execution
            // manager (nautilus@0.70, `command_refused` and
            // `observe_order_event`), so a sibling command still awaiting its answer loses
            // inflight recovery. Guessing the id adapter-side (a per-order
            // queue of dispatched command ids) was weighed and refused: this
            // venue also sends OrderUpdated with no command behind it (a
            // contingent sibling's shrink, a parent's release, a trailing
            // activation), admission refusals ride a priority lane that does
            // not keep command order, and havoc reorders, drops and duplicates
            // frames. A wrong `Some(id)` is worse than `None`, because the
            // order FSM's `command_refused` returns without restoring the
            // status when the named command is not pending, which can strand an
            // order in PendingUpdate or PendingCancel. Exact attribution needs
            // the venue to echo a command id on the direct answer; until then
            // only the locally synthesized transport refusals, where the
            // adapter holds the command, carry one.
            let event = OrderUpdated::new(
                ctx.trader_id,
                record.strategy_id,
                record.instrument_id,
                client_order_id,
                updated_quantity,
                UUID4::new(),
                UnixNanos::from(ts_event),
                now_unix_nanos(ctx.sim),
                false,
                Some(venue_order_id),
                Some(ctx.account_id),
                updated_price,
                updated_trigger_price,
                None,
                record.quote_quantity,
            );
            ctx.emit(|e| e.send_order_event(OrderEventAny::Updated(event)));
        }
        VenueMessage::OrderModifyRejected {
            client_order_id,
            venue_order_id,
            reason,
            ts_event,
        } => {
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            // No causation id: see the venue-answer note on the OrderUpdated
            // arm above.
            emit_modify_rejected(
                client_order_id,
                venue_order_id.as_deref().and_then(wire_venue_order_id),
                reason,
                UnixNanos::from(ts_event),
                None,
                ctx,
            );
        }
        VenueMessage::OrderCancelRejected {
            client_order_id,
            venue_order_id,
            reason,
            ts_event,
        } => {
            // A venue-originated cancel rejection. emit_cancel_rejected leaves
            // the mirror's status untouched (nautilus restores the pre-cancel
            // status) and handles the unknown-order drop, exactly as the
            // transport-failure path does - the only differences are the wire
            // timestamp and the possibly-named venue id, both passed through.
            let Some(client_order_id) = wire_client_order_id(&client_order_id) else {
                return;
            };
            emit_cancel_rejected(
                client_order_id,
                venue_order_id.as_deref().and_then(wire_venue_order_id),
                reason,
                UnixNanos::from(ts_event),
                // No causation id: see the venue-answer note on the
                // OrderUpdated arm above.
                None,
                ctx,
            );
        }
        VenueMessage::OrderFilled(fill) => handle_order_filled(&fill, ctx),
        // Venue-truth query replies: resolve the waiter registered under the
        // echoed correlation id. A reply with no waiter is a straggler whose
        // requester already timed out (inbound havoc delayed it past the
        // request timeout) or a duplicate - log it and move on; the content
        // was truthful either way, only the delivery was havoc'd.
        VenueMessage::OrderStatusSnapshot(snapshot) => {
            let waiter = lock_recover(&ctx.pending, "pending queries")
                .orders
                .remove(&snapshot.request_id);
            match waiter {
                Some(reply_tx) => {
                    if let Err(snapshot) = reply_tx.send(snapshot) {
                        tracing::warn!(
                            request_id = %snapshot.request_id,
                            "order status reply arrived after its requester gave up"
                        );
                    }
                }
                None => tracing::warn!(
                    request_id = %snapshot.request_id,
                    "unsolicited order status snapshot (timed-out or duplicate reply)"
                ),
            }
        }
        VenueMessage::FillSnapshot(snapshot) => {
            let waiter = lock_recover(&ctx.pending, "pending queries")
                .fills
                .remove(&snapshot.request_id);
            match waiter {
                Some(reply_tx) => {
                    if let Err(snapshot) = reply_tx.send(snapshot) {
                        tracing::warn!(
                            request_id = %snapshot.request_id,
                            "fill snapshot reply arrived after its requester gave up"
                        );
                    }
                }
                None => tracing::warn!(
                    request_id = %snapshot.request_id,
                    "unsolicited fill snapshot (timed-out or duplicate reply)"
                ),
            }
        }
        VenueMessage::AccountState(state) => {
            handle_account_state(&state, ctx, None);
        }
        VenueMessage::Heartbeat { .. } => {
            tracing::trace!("ignoring venue heartbeat on execution path");
        }
        VenueMessage::ProtocolError { reason, .. } => {
            // Untargeted (no client_order_id to attribute it to, unlike
            // OrderRejected), so there is no nautilus order event to raise -
            // just make the venue-side decode failure visible in the adapter's
            // own logs.
            tracing::warn!(%reason, "venue reported a protocol error");
        }
        VenueMessage::AdmissionRejected {
            subject,
            reason,
            retryable,
            ts_event,
        } => {
            // The marker itself, and it is the whole reason `retryable` is on the wire.
            //
            // Nautilus's `OrderRejected` carries a reason string and nothing
            // else this adapter may set, so an admission refusal and a business
            // rejection ("insufficient balance", "market closed") arrive at a
            // strategy in the same shape. A consumer that wanted to treat
            // backpressure as retryable had only the venue's wording to key on,
            // and correctly refused to hang a quarantine decision on our prose.
            //
            // So the wording stops being prose and becomes a contract: a
            // retryable refusal's reason is prefixed with
            // `RETRYABLE_REJECT_PREFIX`, that prefix is a public constant of
            // this crate, and `a_retryable_admission_refusal_is_marked_for_the_consumer`
            // pins it. A consumer matches the constant, not a sentence. The
            // venue's own reason follows it unchanged, so an operator reading
            // logs still learns which refusal it was.
            let reason = mark_retryable(&reason, retryable);
            match subject {
            mogwai_protocol::AdmissionSubject::Submit { client_order_id } => {
                handle_exec_message(
                    VenueMessage::OrderRejected {
                        client_order_id,
                        reason,
                        ts_event,
                    },
                    ctx,
                );
            }
            mogwai_protocol::AdmissionSubject::SubmitGroup { order_list_id } => {
                // The venue refused the whole group and named the list, because
                // a group is admitted or refused whole and naming one member
                // would be as wrong as naming none. Fan it back out to every
                // leg: nautilus has no order-list-scoped rejection event, so a
                // leg that got no answer would sit in the strategy's book
                // forever waiting on one.
                let members = lock_recover(&ctx.state, "exec state").peek_group(&order_list_id);
                match members {
                    Some(members) if !members.is_empty() => {
                        for client_order_id in members {
                            handle_exec_message(
                                VenueMessage::OrderRejected {
                                    client_order_id: client_order_id.to_string(),
                                    reason: reason.clone(),
                                    ts_event,
                                },
                                ctx,
                            );
                        }
                    }
                    // The dispatch record aged out of the bounded ring, or this
                    // client never sent that list. Nothing can be attributed,
                    // so say so loudly rather than swallow a refusal.
                    _ => tracing::error!(
                        %order_list_id,
                        %reason,
                        "venue refused an order group this client cannot attribute to its legs; \
                         those orders will not receive a rejection"
                    ),
                }
            }
            mogwai_protocol::AdmissionSubject::Cancel { client_order_id } => {
                handle_exec_message(
                    VenueMessage::OrderCancelRejected {
                        client_order_id,
                        venue_order_id: None,
                        reason,
                        ts_event,
                    },
                    ctx,
                );
            }
            mogwai_protocol::AdmissionSubject::Modify { client_order_id } => {
                handle_exec_message(
                    VenueMessage::OrderModifyRejected {
                        client_order_id,
                        venue_order_id: None,
                        reason,
                        ts_event,
                    },
                    ctx,
                );
            }
            mogwai_protocol::AdmissionSubject::Query { request_id, query } => {
                // Drop the waiter rather than answer it. An empty snapshot
                // would be a false venue truth - "you have no orders" when the
                // venue in fact never looked - and the mirror would reconcile
                // against it. Dropping the oneshot sender wakes the requester
                // with a `RecvError` immediately, exactly as a disconnect does,
                // so it fails fast instead of waiting out its query timeout for
                // a reply the venue has said it will never send.
                //
                // The `query` discriminator is what makes this safe: the two
                // waiter maps are separate and the protocol nowhere requires
                // request ids to be unique across them, so probing both could
                // wake the wrong waiter on a collision.
                let mut pending = lock_recover(&ctx.pending, "pending queries");
                let woken = match query {
                    mogwai_protocol::QueryKind::Orders => {
                        pending.orders.remove(&request_id).is_some()
                    }
                    mogwai_protocol::QueryKind::Fills => {
                        pending.fills.remove(&request_id).is_some()
                    }
                    // History waiters live on the data leg, which owns the
                    // river and is the only half that asks for a page. An
                    // execution socket holds no such waiter, so there is
                    // nothing here to wake - and probing the order or fill maps
                    // for a history id could wake the wrong waiter, which is
                    // the exact collision the discriminator exists to prevent.
                    mogwai_protocol::QueryKind::HistoryTrades
                    | mogwai_protocol::QueryKind::HistoryQuotes => false,
                };
                drop(pending);
                tracing::warn!(
                    %request_id,
                    ?query,
                    %reason,
                    woken,
                    "venue refused a venue-truth query; failing its waiter now"
                );
            }
            mogwai_protocol::AdmissionSubject::Frame {} => {
                // A whole outbound batch the venue discarded, so the events it
                // carried are simply gone. Same severity and same wording as
                // the `FeedLagged` arm below, and for the same reason: the
                // mirror may now disagree with venue truth and only a host-
                // driven reconciliation can settle it. Nothing here can trigger
                // that, and the missing piece is upstream: nautilus has no
                // client-initiated reconciliation request the execution engine
                // would service on a client's behalf, so this client cannot say
                // "my mirror is suspect, re-run mass status" without owning an
                // async handle to itself, which it is `!Send` and cannot.
                tracing::error!(
                    ?subject,
                    %reason,
                    "venue refused a whole execution frame; order events may be missing and the mirror should be reconciled against venue truth"
                );
            }
            }
        }
        VenueMessage::FeedLagged {
            episode,
            skipped,
            skipped_total,
            ..
        } => {
            // Never an execution signal, and it used to be logged as one. This
            // frame reports that the boat's market ring overwrote frames before
            // this socket read them. Execution output never travels that ring:
            // it is queued on the held lane and pumped into the same writer, so
            // a ring overrun cannot drop, reorder or overwrite an order event.
            // Claiming the mirror might disagree with venue truth here asked a
            // host to reconcile a book that was never in doubt.
            //
            // The venue does have a signal for genuinely lost execution output,
            // and it is the `AdmissionSubject::Frame {}` arm above: a whole
            // outbound batch the venue refused. That one means what this one was
            // saying.
            //
            // `warn` rather than `error`: this socket consumes the market tape only
            // to discard it, so the loss costs the execution leg nothing. What
            // it indicates is that this connection is not draining fast enough,
            // which is worth knowing and is not a fault.
            tracing::warn!(
                episode,
                skipped,
                skipped_total,
                "venue declared a market-view gap on the execution socket; the execution stream is unaffected and no reconciliation is owed"
            );
        }
        // Market data is handled by the data client, and so is history: the
        // execution leg never asks for a page, so one arriving here would be a
        // reply to a request this half did not make.
        VenueMessage::Trade(_)
        | VenueMessage::Quote(_)
        | VenueMessage::FundingRate { .. }
        | VenueMessage::HistoryPage { .. }
        | VenueMessage::HistoryRejected { .. }
        | VenueMessage::HavocDiagnostic { .. }
        // A clean completion is a transport concern, whether the RUN ended or
        // this passenger's own duration did. The reader owns reconnect policy;
        // the execution event translator has no event to publish for either.
        | VenueMessage::RunComplete { .. }
        | VenueMessage::PassengerDurationComplete { .. } => {}
    }
}

fn handle_order_filled(fill: &mogwai_protocol::OrderFilled, ctx: &ExecContext) {
    let Some(client_order_id) = wire_client_order_id(&fill.client_order_id) else {
        return;
    };
    let Some(def) = instrument_def(&ctx.instruments, &fill.symbol) else {
        // A missing instrument def here is a legitimate miss (the instrument
        // cache has not been seeded yet), not a divergence: dropping a real
        // fill silently strands the order in Submitted/Accepted forever, so
        // surface it. (The DropNextAccountUpdate divergence drops account
        // snapshots, not fills, so warning here does not mask it.)
        tracing::warn!(
            symbol = %fill.symbol,
            order = %client_order_id,
            trade = %fill.trade_id,
            "dropping order fill: no instrument def (cache not seeded?)"
        );
        return;
    };
    let settlement_currency = def.class.settlement_currency();
    let Ok(quote_currency) = Currency::from_str(settlement_currency) else {
        tracing::warn!(
            symbol = %fill.symbol,
            quote = %settlement_currency,
            order = %client_order_id,
            "dropping order fill: unknown quote currency"
        );
        return;
    };
    let Some(venue_order_id) = wire_venue_order_id(&fill.venue_order_id) else {
        return;
    };
    // Nautilus caps a `TradeId` at 36 non-empty ASCII chars and the panicking
    // constructors (`TradeId::new`, the `From` impls) assert past that. The
    // engine's ids are short, but this is a wire value: a venue bug or havoc
    // corruption sending an over-long/empty/non-ASCII id must drop the fill
    // with a warning rather than panic the unsupervised exec task (the same
    // discipline convert.rs applies to the data-side synthetic trade ids).
    let trade_id = match TradeId::new_checked(&fill.trade_id) {
        Ok(trade_id) => trade_id,
        Err(err) => {
            tracing::warn!(
                order = %client_order_id,
                trade = %fill.trade_id,
                error = %err,
                "dropping order fill: unrepresentable trade id"
            );
            return;
        }
    };
    // Convert the wire price/qty before mutating the mirror so a hostile fill
    // value that overflows nautilus Price/Quantity drops the whole fill with a
    // warning rather than panicking the exec task or leaving the mirror
    // advanced with no event emitted.
    let last_qty = match convert::quantity(fill.last_qty, def.size_precision) {
        Ok(last_qty) => last_qty,
        Err(err) => {
            tracing::warn!(
                order = %client_order_id,
                trade = %trade_id,
                error = %err,
                "dropping order fill: unrepresentable last_qty"
            );
            return;
        }
    };
    let last_px = match convert::price(fill.last_px, def.price_precision) {
        Ok(last_px) => last_px,
        Err(err) => {
            tracing::warn!(
                order = %client_order_id,
                trade = %trade_id,
                error = %err,
                "dropping order fill: unrepresentable last_px"
            );
            return;
        }
    };
    // A repeated `trade_id` for this order is a duplicate fill: the duplicate
    // OrderFilled wire event is still forwarded below (the intended divergence),
    // but the reconciliation mirror must apply each economic fill exactly once,
    // so the second sighting skips the mutation.
    // The duplicate flag guards only the mirror mutation inside the closure;
    // the wire event is forwarded either way (the intended divergence), and
    // fill reports now come from the venue-truth QueryFills rather than any
    // mirror fill store, so nothing outside the closure branches on it.
    let Some((record, _is_duplicate)) = with_order_record(&ctx.state, client_order_id, |record| {
        let is_duplicate = !record.seen_trades.insert(trade_id);
        if !is_duplicate {
            // Terminal-state guard (see the OrderAccepted arm): a partial fill
            // transposed behind the cancel (or the final fill) that ended the
            // order must still book its economics - money moved at the venue,
            // but must not regress the terminal status back to `PartiallyFilled`
            // and re-open a closed order in the reconciliation mirror.
            if !record.status.is_closed() {
                record.status = if fill.leaves_qty.is_zero() {
                    OrderStatus::Filled
                } else {
                    OrderStatus::PartiallyFilled
                };
            }
            record.venue_order_id = Some(venue_order_id);
            // A reordered fill carries an older ts_event than the event that
            // already advanced the record; only ever move ts_last forward so
            // the mirror's in_time_range filtering does not walk backward.
            record.ts_last = record.ts_last.max(UnixNanos::from(fill.ts_event));
        }
        (record.clone(), is_duplicate)
    }) else {
        // The worst silent drop on this path: money moved at the venue and no
        // nautilus event can be built (same limitation as the reject
        // arms - the mirror lacks the order, so there is no real strategy_id/
        // instrument_id to emit with). Make it loud.
        tracing::warn!(
            order = %client_order_id,
            trade = %trade_id,
            venue_order_id = %venue_order_id,
            "order fill for an order the mirror does not know; \
             fill not surfaced to nautilus"
        );
        return;
    };

    // The venue always states a commission, so it always reaches nautilus,
    // a zero included: `Some(zero)` in the venue-named currency, exactly what
    // `fill_report_from_wire` builds for the same row, so a fill delivered
    // live and one rebuilt by reconciliation agree. An absent commission
    // means one the venue charged that cannot be represented. The mirror is
    // already advanced and the fill must still emit, so that degrades to
    // `None` with a warning rather than panicking or dropping the fill - and
    // that includes an unknown currency code, which is no evidence for the
    // settlement currency and is never relabelled as it.
    let commission = match Currency::from_str(&fill.commission_currency) {
        Err(err) => {
            tracing::warn!(
                order = %client_order_id,
                trade = %trade_id,
                currency = %fill.commission_currency,
                error = %err,
                "reporting fill without commission: unknown commission currency"
            );
            None
        }
        Ok(commission_currency) => match convert::money(fill.commission, commission_currency) {
            Ok(money) => Some(money),
            Err(err) => {
                tracing::warn!(
                    order = %client_order_id,
                    trade = %trade_id,
                    error = %err,
                    "reporting fill without commission: unrepresentable amount"
                );
                None
            }
        },
    };
    // The liquidity side is the wire's own `fill.liquidity_side`, mapped one to
    // one below; nothing is inferred or defaulted here.
    let position_id = fill
        .position_id
        .as_deref()
        .and_then(|id| PositionId::new_checked(id).ok());
    let event = OrderFilled::new(
        ctx.trader_id,
        record.strategy_id,
        record.instrument_id,
        client_order_id,
        venue_order_id,
        ctx.account_id,
        trade_id,
        record.order_side,
        record.order_type,
        last_qty,
        last_px,
        quote_currency,
        match fill.liquidity_side {
            mogwai_protocol::LiquiditySide::Maker => LiquiditySide::Maker,
            mogwai_protocol::LiquiditySide::Taker => LiquiditySide::Taker,
        },
        UUID4::new(),
        UnixNanos::from(fill.ts_event),
        now_unix_nanos(ctx.sim),
        false,
        position_id,
        commission,
        // Fill `info` stays empty. It has carried v2 venue metadata since
        // nautilus 0.68. Every field the wire fill carries is
        // already mapped into a typed slot above, so nothing the venue sends
        // is discarded; nautilus's own execution, portfolio and position code
        // never reads the bag; and `FillReport` has no bag at all
        // (nautilus@0.70, `OrderFilled::info`, `FillReport`), so a
        // reconciled fill would lose anything put here regardless. The one
        // provenance worth carrying, a venue-initiated liquidation or risk
        // flatten, does not reach this handler at all: that fill's delivery
        // path is the gap, and a key here cannot close it.
        None,
    );
    ctx.emit(|e| e.send_order_event(OrderEventAny::Filled(event)));
}

/// What `check_applied_account` found wrong with the host's row, and the
/// currencies the next attempt's replacement must carry as zero rows.
struct StaleCache {
    reason: String,
    currencies: Vec<String>,
}

/// The account type nautilus applies states by: the cached row's variant,
/// which a config does not override.
fn account_type_of(
    account: &nautilus_model::accounts::AccountAny,
) -> nautilus_model::enums::AccountType {
    use nautilus_model::{accounts::AccountAny, enums::AccountType};
    match account {
        AccountAny::Margin(_) => AccountType::Margin,
        AccountAny::Cash(_) => AccountType::Cash,
        AccountAny::Betting(_) => AccountType::Betting,
        AccountAny::Wallet(_) => AccountType::Wallet,
    }
}

/// One account snapshot as handed to nautilus: the event's id, how it was
/// admitted, and the rows it actually carried, which `establish_account`
/// checks the host's cache against once the event is applied.
struct ForwardedAccount {
    event_id: UUID4,
    admitted: Admitted,
    balances: Vec<AccountBalance>,
    margins: Vec<MarginBalance>,
}

/// The snapshot's margin rows as nautilus `MarginBalance`s, and whether every
/// wire row is represented in them.
///
/// A row whose symbol has an instrument definition is forwarded under that
/// instrument id. A row with none (a symbol this client never seeded, which
/// an open instrument set makes ordinary rather than rare) is unattributed,
/// and nautilus files unattributed rows in its cross-margin map keyed by
/// currency alone with last-wins insertion, so two such rows in one currency
/// would keep only the second. They are therefore folded here into one row
/// per currency, each wire row converted on its own (the per-row rounding an
/// attributed row gets) and the converted amounts summed with
/// `Money::checked_add`, which refuses a sum outside the `Money` range. A
/// bucket whose sum fails drops every row that contributed to it.
fn margin_rows(
    margins: &[mogwai_protocol::PostedMargin],
    instruments: &HashMap<Symbol, InstrumentDef>,
) -> (Vec<MarginBalance>, bool) {
    let mut rows = Vec::new();
    let mut kept = 0usize;
    // Per currency code: the folded amounts (None once a sum failed) and how
    // many wire rows contributed.
    let mut unattributed: std::collections::BTreeMap<String, (Option<(Money, Money)>, usize)> =
        std::collections::BTreeMap::new();
    for margin in margins {
        let converted = Currency::from_str(&margin.currency)
            .map_err(|err| anyhow::anyhow!("currency unknown to nautilus: {err}"))
            .and_then(|currency| {
                let initial = convert::money(margin.initial, currency).context("initial")?;
                let maintenance =
                    convert::money(margin.maintenance, currency).context("maintenance")?;
                Ok((initial, maintenance))
            });
        let (initial, maintenance) = match converted {
            Ok(amounts) => amounts,
            Err(err) => {
                tracing::warn!(
                    symbol = %margin.symbol,
                    currency = %margin.currency,
                    error = %err,
                    "dropping margin row: not representable in nautilus"
                );
                continue;
            }
        };
        // A margin row whose symbol cannot form an instrument id keeps the
        // amount and drops only the attribution, which is what the
        // absent-def case already does.
        let instrument_id = instruments
            .get(&margin.symbol)
            .and_then(|def| convert::instrument_id(def).ok());
        if instrument_id.is_none() {
            let entry = unattributed
                .entry(initial.currency.code.to_string())
                .or_insert((
                    Some((Money::zero(initial.currency), Money::zero(initial.currency))),
                    0,
                ));
            entry.1 += 1;
            entry.0 = entry.0.and_then(|(sum_initial, sum_maintenance)| {
                Some((
                    sum_initial.checked_add(initial)?,
                    sum_maintenance.checked_add(maintenance)?,
                ))
            });
            continue;
        }
        match MarginBalance::new_checked(initial, maintenance, instrument_id) {
            Ok(balance) => {
                rows.push(balance);
                kept += 1;
            }
            Err(err) => {
                tracing::warn!(
                    symbol = %margin.symbol,
                    currency = %margin.currency,
                    error = %err,
                    "dropping invalid margin balance"
                );
            }
        }
    }
    for (code, (sum, contributors)) in unattributed {
        match sum
            .map(|(initial, maintenance)| MarginBalance::new_checked(initial, maintenance, None))
        {
            Some(Ok(balance)) => {
                rows.push(balance);
                kept += contributors;
            }
            Some(Err(err)) => tracing::warn!(
                currency = %code,
                contributors,
                error = %err,
                "dropping every unattributed margin row in this currency: the folded row is invalid"
            ),
            None => tracing::warn!(
                currency = %code,
                contributors,
                "dropping every unattributed margin row in this currency: their sum is outside \
                 the Money range"
            ),
        }
    }
    (rows, kept == margins.len())
}

/// Admits and forwards one account snapshot, returning what was handed to
/// nautilus, or `None` if it was refused.
///
/// `pull_dial` is the dial a connect-time pull was checked against. It is
/// asked again here, under the guard that admits and emits, because a check
/// in an earlier hold leaves a window: the dial can close with `bound` still
/// naming its ledger, the venue can then replace that ledger, and a pull of
/// the dead ledger would otherwise be admitted as a replacement and reach
/// nautilus before connect's own final check failed it. The pump passes
/// `None`: a pushed frame belongs to whatever dial carried it.
fn handle_account_state(
    state: &mogwai_protocol::AccountState,
    ctx: &ExecContext,
    pull_dial: Option<u64>,
) -> Option<ForwardedAccount> {
    // The wire's account id is deliberately not compared against the configured
    // one here, and the difference matters more on this path than on the connect
    // path: this used to drop a snapshot whose label differed, so a venue and a
    // client that named the account differently produced a client whose balances
    // silently stopped updating while every fill still arrived.
    //
    // The drop guarded against adopting a misrouted snapshot back when the
    // account was an addressable slot a venue could route one to the wrong one
    // of. The scope that survives is the connection, not the venue: a venue does
    // hold several ledgers, one per account id, but a socket names
    // exactly one on its `/ws?account=` upgrade and only that one's state comes
    // back down it. So there is nothing to be misrouted from on this path, and a dropped
    // snapshot can only lose state that was correct. The configured id is
    // stamped on below, as it always was; `note_account_label` says once at
    // connect if the two names differ. `reference/architecture-runtime.md` carries the
    // argument in full, including what would have to change first if a socket
    // ever carried several ledgers.
    let ts_event = UnixNanos::from(state.ts_event);
    let balances: Vec<AccountBalance> = state
        .balances
        .iter()
        .filter_map(|balance| {
            // Warn on a balance whose currency string nautilus cannot represent,
            // matching every other unrepresentable-amount drop in this closure
            // A bare `.ok()?` swallowed the whole currency's balance with
            // no diagnostic, so an account snapshot silently under-reported.
            let currency = match Currency::from_str(&balance.currency) {
                Ok(currency) => currency,
                Err(err) => {
                    tracing::warn!(
                        currency = %balance.currency,
                        error = %err,
                        "dropping account balance: currency unknown to nautilus"
                    );
                    return None;
                }
            };
            // A row that cannot be represented is dropped with a warning
            // rather than panicking the exec task that books the snapshot.
            // Nautilus applies balances per currency (an upsert), so a dropped
            // row is not an absent currency: the account keeps that
            // currency's previous balance until a later snapshot carries a
            // representable row for it. The drop is therefore reserved for
            // rows that cannot be made right; see `balance_row`.
            match balance_row(balance, currency) {
                Ok(row) => Some(row),
                Err(err) => {
                    tracing::warn!(
                        currency = %balance.currency,
                        error = %err,
                        "dropping account balance; nautilus keeps this currency's previous balance"
                    );
                    None
                }
            }
        })
        .collect();
    let (margins, margins_whole) = {
        let instruments = lock_recover(&ctx.instruments, "instrument definitions");
        margin_rows(&state.margins, &instruments)
    };

    // The guard is held through the emit below, not only through admission.
    // Admission orders snapshots against the watermark, but nautilus applies
    // them in channel order, so the two orders agree only if no other producer
    // can admit and enqueue between this one's admission and its enqueue. The
    // producers are the WS pump and the connect-time venue-truth pull. With the
    // guard released early, a pull admitted at one instant could be overtaken
    // by a newer pushed snapshot that admits and enqueues first, and the older
    // pull would then land last and stay applied. `ExecContext::emit` takes only
    // the generation atomic and the sink witness, never this mutex, and the
    // send is a non-blocking enqueue, so holding it across the emit adds no
    // lock cycle.
    let mut mirror = lock_recover(&ctx.state, "execution state");
    // Asked under the guard, before the watermark moves: a frame a retired
    // generation's task translates would otherwise advance the watermark over
    // a capture the emit below then refuses to send. See `ExecContext::is_live`.
    if !ctx.is_live() {
        return None;
    }
    if let Some(dial) = pull_dial
        && !MogwaiExecutionClient::dial_still_live(&mirror.account, dial)
    {
        tracing::warn!(
            dial,
            "dropping a connect-time account pull: the dial it was checked against is gone"
        );
        return None;
    }
    let whole = balances.len() == state.balances.len() && margins_whole;
    // A pull establishes only after `establish_account` has seen it applied
    // and checked what it left in the cache, so admission is told it may
    // not; a background redial must not be told the ledger is held while
    // that check is still pending.
    let applies = pull_dial.is_none() && host_applies(ctx.account_type, &balances);
    let admitted = mirror.admit_account_snapshot(state.order.as_ref(), whole, applies)?;
    if admitted == Admitted::Degraded {
        tracing::warn!(
            ts_event = ts_event.as_u64(),
            balances_kept = balances.len(),
            balances_sent = state.balances.len(),
            margins_kept = margins.len(),
            margins_sent = state.margins.len(),
            "forwarding a degraded account snapshot: it establishes nothing; a dropped balance \
             row keeps the host's previous value, but a dropped margin contribution is absent \
             from the margins a margin account replaces wholesale"
        );
    }
    let mut balances = balances;
    let mut info = risk_info(state.risk.as_ref());
    if admitted == Admitted::Replacement {
        // A ledger the host holds no whole view of: every currency it may
        // still carry from an earlier ledger gets an explicit zero row, and
        // the frame carries nautilus's completeness flag. The rows are what
        // make an otherwise empty frame non-empty, which is the only way a
        // margin account routes it and clears its old margin maps - nautilus
        // decides that before the flag adds anything. The flag covers what
        // this adapter cannot see: a currency the host's cache holds that
        // neither this adapter nor its `connect` scan knew of.
        let carried: std::collections::BTreeSet<String> = balances
            .iter()
            .map(|balance| balance.currency.code.to_string())
            .collect();
        for code in mirror.account.currencies.difference(&carried) {
            if let Ok(currency) = Currency::from_str(code) {
                let zero = Money::zero(currency);
                balances.push(AccountBalance::new(zero, zero, zero));
            }
        }
        info.push((
            BALANCES_SNAPSHOT_COMPLETE_INFO_KEY.to_owned(),
            serde_json::Value::Bool(true),
        ));
    }
    mirror.account.currencies.extend(
        balances
            .iter()
            .map(|balance| balance.currency.code.to_string()),
    );
    // Floored at the last stamp handed over. Nautilus's completeness gate
    // compares against its own last event, and the venue's stamps run on the
    // venue clock for a pull and on a boat clock for a push, so an unfloored
    // replacement can sit behind a frame it supersedes. The capture's own
    // stamp is kept in `info` whenever the floor moved it, so the event still
    // says when the venue took it.
    let emitted_ts = ts_event.max(mirror.account.ts_floor);
    if emitted_ts != ts_event {
        info.push((
            WIRE_TS_EVENT_INFO_KEY.to_owned(),
            serde_json::Value::from(state.ts_event),
        ));
    }
    mirror.account.ts_floor = emitted_ts;
    // The state is built here, with this venue's simulated `ts_init`, and
    // handed to the infallible send. The upstream `try_emit_account_state` is
    // public and fallible but generates the event itself off the emitter's
    // realtime clock, which would silently replace the simulated stamp - so the
    // witness, not the return value, is what reports sink loss on this path.
    let event_id = UUID4::new();
    let forwarded = ForwardedAccount {
        event_id,
        admitted,
        balances: balances.clone(),
        margins: margins.clone(),
    };
    let account_state = NautilusAccountState::new(
        ctx.account_id,
        ctx.account_type,
        balances,
        margins,
        true,
        event_id,
        emitted_ts,
        now_unix_nanos(ctx.sim),
        None,
    )
    .with_info((!info.is_empty()).then(|| Params::new(info.into_iter().collect())));
    ctx.emit(|e| e.send_account_state(account_state));
    drop(mirror);
    Some(forwarded)
}

/// Whether a host account of `account_type` is known to apply a state carrying
/// `balances`, read off nautilus's `Account::apply` implementations at the
/// pinned release.
///
/// The adapter cannot observe application on the pump path: its tasks run off
/// the runner's thread and the cache is the runner's `Rc<RefCell<..>>`, so the
/// only place it sees an event applied is `connect`, by event id. What it can
/// do is predict the refusal, which nautilus makes deterministic per account
/// type. A margin account refuses nothing but a foreign account id, which this
/// adapter never sends. A cash account built from venue state never allows
/// borrowing and refuses any negative total, and a betting account refuses
/// one unconditionally; a venue running an unfunded account drives a total
/// negative routinely (`docs/config.md`). A wallet account validates and
/// normalizes against its own reservations, which the adapter cannot see, so
/// it is never predicted to apply and is established only by `connect`'s
/// observation.
///
/// Used for establishment only, never for ordering, and wrong only in the safe
/// direction: a cash row a host built with borrowing allowed is predicted to
/// refuse a state it takes, which costs one more capture on the next dial.
/// The first state, which creates the row, is taken without the check; that
/// case runs through `connect`, which observes it.
fn host_applies(
    account_type: nautilus_model::enums::AccountType,
    balances: &[AccountBalance],
) -> bool {
    use nautilus_model::enums::AccountType;
    match account_type {
        AccountType::Margin => true,
        AccountType::Cash | AccountType::Betting => {
            balances.iter().all(|balance| !balance.total.is_negative())
        }
        _ => false,
    }
}

/// The `info` key carrying a forwarded account snapshot's own `ts_event` when
/// the adapter floored the event's stamp at an earlier forwarded one. The
/// stamp is on the venue clock for a pull and on the boat clock for a push.
pub(crate) const WIRE_TS_EVENT_INFO_KEY: &str = "mogwai_wire_ts_event";

/// One wire balance row as a nautilus `AccountBalance`, or the reason it
/// cannot be one.
///
/// Each wire amount is an exact decimal, and each is rounded to the currency's
/// precision on its own, so a row whose wire amounts satisfy `locked + free ==
/// total` can still fail nautilus's fixed-point identity after rounding. Such a
/// row is the venue's truth, and dropping it would leave nautilus holding the
/// previous value for the currency (balances are upserted per currency), so it
/// is repaired instead: `total` and `locked` are kept as rounded and `free` is
/// derived as their difference, which restores the identity and moves `free` by
/// at most the rounding step.
///
/// A row whose wire amounts do not themselves satisfy the identity is the
/// venue contradicting itself (a havoc'd or corrupt frame). That is not
/// repaired: choosing which of the three numbers to believe would fabricate a
/// balance, so it is refused and the caller drops it. An amount `Money` cannot
/// hold is refused the same way. `AccountBalance::new` asserts the identity and
/// would panic the unsupervised exec task, hence `new_checked`.
fn balance_row(
    balance: &mogwai_protocol::Balance,
    currency: Currency,
) -> anyhow::Result<AccountBalance> {
    let total = convert::money(balance.total, currency).context("total")?;
    let locked = convert::money(balance.locked, currency).context("locked")?;
    let free = convert::money(balance.free, currency).context("free")?;
    let first = match AccountBalance::new_checked(total, locked, free) {
        Ok(row) => return Ok(row),
        Err(err) => err,
    };
    let consistent_on_wire = balance
        .locked
        .checked_add(balance.free)
        .is_some_and(|sum| sum == balance.total);
    if !consistent_on_wire {
        anyhow::bail!("locked + free != total on the wire: {first}");
    }
    let derived = total
        .as_decimal()
        .checked_sub(locked.as_decimal())
        .ok_or_else(|| anyhow::anyhow!("derived free overflows: {first}"))?;
    let free = convert::money(derived, currency).context("derived free")?;
    AccountBalance::new_checked(total, locked, free).context("locked + free != total after repair")
}

/// The venue's risk state rendered into nautilus's account info bag, so a
/// strategy can size against its own remaining drawdown.
///
/// The info bag is the whole answer here, not a workaround, and the contrast
/// with the forex multiplier is the reason. That one is refused rather than
/// preserved, because nautilus computes notional itself at an implicit
/// multiplier of one, so a preserved value would sit beside a wrong number.
/// Nautilus computes nothing about prop-firm drawdown - it has no concept of a
/// trailing floor or a daily loss limit - so there is no wrong number for
/// these to sit beside. They are the only account budget in the system.
///
/// Every decimal stays a JSON string, for the reason the wire types spell them
/// that way: these are money quantities, and a JSON number decodes through
/// `f64`. A strategy reads them back with `get_str` and parses, which is
/// lossless; `get_f64` on these keys would silently reintroduce exactly the
/// tolerance the string spelling exists to prevent.
///
/// `None` for an unpoliced account, which has no thresholds and so no budget.
/// An empty bag would be indistinguishable from a policed account whose
/// optionals are all absent.
fn risk_info(risk: Option<&mogwai_protocol::risk::RiskState>) -> Vec<(String, serde_json::Value)> {
    use mogwai_protocol::risk::info_keys;
    let mut info: Vec<(String, serde_json::Value)> = Vec::new();
    let Some(risk) = risk else {
        return info;
    };
    let mut put = |key: &str, value: Option<rust_decimal::Decimal>| {
        if let Some(value) = value {
            info.push((key.into(), serde_json::Value::String(value.to_string())));
        }
    };
    put(info_keys::EQUITY, Some(risk.equity));
    put(info_keys::PEAK_EQUITY, Some(risk.peak_equity));
    put(info_keys::DAY_OPEN_EQUITY, Some(risk.day_open_equity));
    put(info_keys::TRAILING_THRESHOLD, risk.trailing_threshold);
    put(info_keys::TRAILING_REMAINING, risk.trailing_remaining);
    put(info_keys::DAILY_REMAINING, risk.daily_remaining);
    put(info_keys::OVERALL_THRESHOLD, risk.overall_threshold);
    put(info_keys::OVERALL_REMAINING, risk.overall_remaining);
    put(info_keys::MAX_POSITION, risk.max_position);
    // The breach, if one has fired. Carried because a strategy that has
    // already been locked or terminated should be able to see that its budget
    // is gone rather than infer it from a remaining that reads at or below
    // zero - the two are not the same, since a `LockUntilReset` lifts at the
    // next boundary and a `Terminate` never does.
    if let Some(breach) = &risk.breached {
        info.push((
            info_keys::BREACHED_RULE.into(),
            serde_json::Value::String(
                serde_json::to_value(breach.rule)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
            ),
        ));
        info.push((
            info_keys::BREACHED_ACTION.into(),
            serde_json::Value::String(
                serde_json::to_value(breach.action)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
            ),
        ));
        info.push((info_keys::BREACHED_TS_EVENT.into(), breach.ts_event.into()));
    }
    info
}

/// Converts a venue-sent `client_order_id` string into a nautilus
/// `ClientOrderId`, dropping the event with a warning instead of panicking.
/// `ClientOrderId::from` routes through the panicking `new`, which nautilus's
/// `check_valid_string_ascii` rejects on an empty, whitespace-only, or
/// non-ASCII string (there is no length cap, unlike `TradeId`). These are wire
/// values, so a venue bug or havoc corruption sending a malformed id must not
/// panic the unsupervised exec task - the same drop-and-warn discipline the
/// fill's `trade_id` already gets.
fn wire_client_order_id(raw: &str) -> Option<ClientOrderId> {
    ClientOrderId::new_checked(raw)
        .map_err(|err| {
            tracing::warn!(
                order = %raw,
                error = %err,
                "dropping exec event: unrepresentable client order id"
            );
        })
        .ok()
}

/// Converts a venue-sent `venue_order_id` string into a nautilus
/// `VenueOrderId`, dropping it with a warning instead of panicking. Same
/// rationale as `wire_client_order_id`: `VenueOrderId::from` panics on empty,
/// whitespace-only, or non-ASCII wire strings.
fn wire_venue_order_id(raw: &str) -> Option<VenueOrderId> {
    VenueOrderId::new_checked(raw)
        .map_err(|err| {
            tracing::warn!(
                venue_order_id = %raw,
                error = %err,
                "dropping exec event: unrepresentable venue order id"
            );
        })
        .ok()
}

fn with_order_record<T>(
    state: &Arc<Mutex<ExecState>>,
    client_order_id: ClientOrderId,
    f: impl FnOnce(&mut OrderRecord) -> T,
) -> Option<T> {
    lock_recover(state, "execution state")
        .orders
        .get_mut(&client_order_id)
        .map(f)
}

fn order_record(
    state: &Arc<Mutex<ExecState>>,
    client_order_id: ClientOrderId,
) -> Option<OrderRecord> {
    lock_recover(state, "execution state")
        .orders
        .get(&client_order_id)
        .cloned()
}

fn position_side(quantity: Decimal) -> PositionSide {
    if quantity.is_sign_positive() && !quantity.is_zero() {
        PositionSide::Long
    } else if quantity.is_sign_negative() {
        PositionSide::Short
    } else {
        PositionSide::Flat
    }
}

fn in_time_range(ts: UnixNanos, start: Option<UnixNanos>, end: Option<UnixNanos>) -> bool {
    start.is_none_or(|start| ts >= start) && end.is_none_or(|end| ts <= end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_client() -> MogwaiExecutionClient {
        let config = MogwaiExecClientConfig {
            base_url: "ws://127.0.0.1:1".into(),
            ..MogwaiExecClientConfig::default()
        };
        let core = ExecutionClientCore::new(
            nautilus_model::identifiers::TraderId::from(crate::config::DEFAULT_TRADER_ID),
            ClientId::from("MOGWAI-EXEC"),
            *MOGWAI_VENUE,
            OmsType::Netting,
            config.account_id,
            config.account_type,
            None,
            std::rc::Rc::new(std::cell::RefCell::new(
                nautilus_common::cache::Cache::default(),
            )),
        );
        MogwaiExecutionClient::new(core, config).expect("test client builds")
    }

    fn client_over(
        cache: std::rc::Rc<std::cell::RefCell<nautilus_common::cache::Cache>>,
    ) -> anyhow::Result<MogwaiExecutionClient> {
        let config = MogwaiExecClientConfig {
            base_url: "ws://127.0.0.1:1".into(),
            ..MogwaiExecClientConfig::default()
        };
        let core = ExecutionClientCore::new(
            nautilus_model::identifiers::TraderId::from(crate::config::DEFAULT_TRADER_ID),
            ClientId::from("MOGWAI-EXEC"),
            *MOGWAI_VENUE,
            OmsType::Netting,
            config.account_id,
            config.account_type,
            None,
            cache,
        );
        MogwaiExecutionClient::new(core, config)
    }

    /// Nautilus keys unattributed margin rows by currency alone with last-wins
    /// insertion, so two symbols with no definition settling in one currency
    /// must reach it as one row carrying both amounts, and still count as a
    /// whole frame.
    #[test]
    fn unattributed_margin_rows_in_one_currency_fold_into_their_sum() {
        let row = |symbol: &str, initial: i64, maintenance: i64| mogwai_protocol::PostedMargin {
            symbol: symbol.into(),
            currency: "USD".to_owned(),
            initial: rust_decimal::Decimal::from(initial),
            maintenance: rust_decimal::Decimal::from(maintenance),
        };
        let (rows, whole) =
            margin_rows(&[row("AAA", 100, 80), row("BBB", 50, 40)], &HashMap::new());
        assert!(whole, "every wire row is represented in the fold");
        assert_eq!(rows.len(), 1, "one cross-margin row per currency: {rows:?}");
        assert_eq!(rows[0].instrument_id, None);
        assert_eq!(
            rows[0].initial.as_decimal(),
            rust_decimal::Decimal::from(150)
        );
        assert_eq!(
            rows[0].maintenance.as_decimal(),
            rust_decimal::Decimal::from(120)
        );
    }

    /// A margin row nautilus cannot represent is dropped and makes the frame
    /// degraded.
    #[test]
    fn an_unrepresentable_margin_row_degrades_the_frame() {
        let rows = [mogwai_protocol::PostedMargin {
            symbol: "AAA".into(),
            currency: "NOT-A-CURRENCY".to_owned(),
            initial: rust_decimal::Decimal::ONE,
            maintenance: rust_decimal::Decimal::ONE,
        }];
        let (kept, whole) = margin_rows(&rows, &HashMap::new());
        assert!(kept.is_empty());
        assert!(!whole);
    }

    /// Two mogwai clients on one host account row cannot order their account
    /// states against each other, so the second is refused at construction;
    /// another host's cache is another row, and dropping the first frees it.
    #[test]
    fn a_second_client_on_one_account_row_is_refused() {
        let cache = std::rc::Rc::new(std::cell::RefCell::new(
            nautilus_common::cache::Cache::default(),
        ));
        let first =
            client_over(std::rc::Rc::clone(&cache)).expect("the first client claims the row");
        let second = client_over(std::rc::Rc::clone(&cache));
        assert!(
            second
                .as_ref()
                .is_err_and(|err| err.to_string().contains("already writes account")),
            "a second client on the same row must be refused"
        );
        drop(second);
        let elsewhere = client_over(std::rc::Rc::new(std::cell::RefCell::new(
            nautilus_common::cache::Cache::default(),
        )));
        assert!(elsewhere.is_ok(), "another cache is another row");
        drop(first);
        assert!(
            client_over(cache).is_ok(),
            "the claim goes with the client that held it"
        );
    }

    /// A mirror seeded with one order in `status`, plus the context that reads
    /// it. `ts_last` is 20 so a rejection stamped earlier can be seen to leave
    /// it alone.
    fn a_mirrored_order(status: OrderStatus) -> (Arc<Mutex<ExecState>>, ExecContext) {
        let state = Arc::new(Mutex::new(ExecState::default()));
        lock_recover(&state, "test state").orders.insert(
            ClientOrderId::from("O-1"),
            OrderRecord {
                strategy_id: nautilus_model::identifiers::StrategyId::from("S-1"),
                instrument_id: InstrumentId::from("EURUSD.MOGWAI"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quote_quantity: false,
                status,
                venue_order_id: Some(VenueOrderId::from("V-1")),
                ts_last: UnixNanos::from(20),
                seen_trades: std::collections::HashSet::new(),
            },
        );
        let trader_id = nautilus_model::identifiers::TraderId::from("TRADER-001");
        let account_id = AccountId::from("MOGWAI-001");
        let ctx = ExecContext {
            emitter: ExecutionEventEmitter::new(
                get_atomic_clock_realtime(),
                trader_id,
                account_id,
                nautilus_model::enums::AccountType::Margin,
                None,
            ),
            state: Arc::clone(&state),
            instruments: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(PendingQueries::default())),
            trader_id,
            account_id,
            account_type: nautilus_model::enums::AccountType::Margin,
            sim: SimClock::identity(),
            // Generation 1 and active, so these mirror tests exercise the
            // ordinary emitting path rather than the refusal. The witness is
            // empty, which reads as "no sink installed" and therefore never as
            // closure - these tests assert on mirror state, not on delivery.
            epoch: Some(1),
            generation: Arc::new(AtomicU64::new(1)),
            sink: Arc::new(Mutex::new(None)),
            sink_dead: Arc::new(AtomicBool::new(false)),
        };
        (state, ctx)
    }

    fn mirrored_status(state: &Arc<Mutex<ExecState>>) -> (OrderStatus, UnixNanos) {
        let state = lock_recover(state, "test state");
        let record = state
            .orders
            .get(&ClientOrderId::from("O-1"))
            .expect("order remains mirrored");
        (record.status, record.ts_last)
    }

    /// A context wired to a real channel, at `epoch`, with the client's active
    /// generation set to `active`. The same sender is installed on the emitter
    /// and as the witness, which is the invariant `start()` maintains.
    fn a_context_on_a_live_channel(
        epoch: Option<u64>,
        active: u64,
    ) -> (
        ExecContext,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Arc<AtomicU64>,
        Arc<AtomicBool>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let trader_id = nautilus_model::identifiers::TraderId::from("TRADER-001");
        let account_id = AccountId::from("MOGWAI-001");
        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            trader_id,
            account_id,
            nautilus_model::enums::AccountType::Margin,
            None,
        );
        emitter.set_sender(tx.clone());
        let generation = Arc::new(AtomicU64::new(active));
        let sink_dead = Arc::new(AtomicBool::new(false));
        let ctx = ExecContext {
            emitter,
            state: Arc::new(Mutex::new(ExecState::default())),
            instruments: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(PendingQueries::default())),
            trader_id,
            account_id,
            account_type: nautilus_model::enums::AccountType::Margin,
            sim: SimClock::identity(),
            epoch,
            generation: Arc::clone(&generation),
            sink: Arc::new(Mutex::new(Some(tx.into()))),
            sink_dead: Arc::clone(&sink_dead),
        };
        (ctx, rx, generation, sink_dead)
    }

    fn a_submitted_event(ctx: &ExecContext) -> OrderEventAny {
        OrderEventAny::Submitted(OrderSubmitted::new(
            ctx.trader_id,
            nautilus_model::identifiers::StrategyId::from("S-1"),
            InstrumentId::from("EURUSD.MOGWAI"),
            ClientOrderId::from("O-1"),
            ctx.account_id,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
    }

    fn mirror_an_order_of(ctx: &ExecContext, order_type: OrderType, status: OrderStatus) {
        lock_recover(&ctx.state, "test state").orders.insert(
            ClientOrderId::from("O-1"),
            OrderRecord {
                strategy_id: nautilus_model::identifiers::StrategyId::from("S-1"),
                instrument_id: InstrumentId::from("EURUSD.MOGWAI"),
                order_side: OrderSide::Buy,
                order_type,
                quote_quantity: false,
                status,
                venue_order_id: Some(VenueOrderId::from("V-1")),
                ts_last: UnixNanos::from(20),
                seen_trades: std::collections::HashSet::new(),
            },
        );
    }

    fn a_wire_trigger() -> VenueMessage {
        VenueMessage::OrderTriggered {
            client_order_id: "O-1".into(),
            venue_order_id: "V-1".into(),
            ts_event: 30,
        }
    }

    /// Nautilus has no `Triggered` state for the market-on-trigger types
    /// (its `TRIGGERABLE_ORDER_TYPES` excludes them): forwarding the venue's
    /// `OrderTriggered` for a stop-market made nautilus log an error-level
    /// "Invalid event for order type" on every normal stop-out. The adapter
    /// consumes the wire message for those three types, leaving the mirror's
    /// status and `ts_last` for the same-instant fill or cancel to advance.
    #[test]
    fn a_market_on_trigger_wire_trigger_is_consumed_without_event_or_mirror_change() {
        for order_type in [
            OrderType::StopMarket,
            OrderType::MarketIfTouched,
            OrderType::TrailingStopMarket,
        ] {
            let (ctx, mut rx, _generation, _sink_dead) = a_context_on_a_live_channel(Some(1), 1);
            mirror_an_order_of(&ctx, order_type, OrderStatus::Accepted);

            handle_exec_message(a_wire_trigger(), &ctx);

            assert!(
                rx.try_recv().is_err(),
                "{order_type:?}: no nautilus event may be emitted for a type with no TRIGGERED state"
            );
            let (status, ts_last) = mirrored_status(&ctx.state);
            assert_eq!(
                status,
                OrderStatus::Accepted,
                "{order_type:?}: mirror status untouched"
            );
            assert_eq!(
                ts_last,
                UnixNanos::from(20),
                "{order_type:?}: mirror ts_last untouched, the fill or cancel advances it"
            );
        }
    }

    /// The limit-on-trigger types keep the full path: nautilus event emitted,
    /// mirror moved to Triggered at the wire instant.
    #[test]
    fn a_limit_on_trigger_wire_trigger_still_reaches_nautilus_and_the_mirror() {
        for order_type in [
            OrderType::StopLimit,
            OrderType::LimitIfTouched,
            OrderType::TrailingStopLimit,
        ] {
            let (ctx, mut rx, _generation, _sink_dead) = a_context_on_a_live_channel(Some(1), 1);
            mirror_an_order_of(&ctx, order_type, OrderStatus::Accepted);

            handle_exec_message(a_wire_trigger(), &ctx);

            let Ok(ExecutionEvent::Order(OrderEventAny::Triggered(event))) = rx.try_recv() else {
                panic!("{order_type:?}: the trigger event must reach nautilus");
            };
            assert_eq!(event.client_order_id, ClientOrderId::from("O-1"));
            let (status, ts_last) = mirrored_status(&ctx.state);
            assert_eq!(status, OrderStatus::Triggered, "{order_type:?}");
            assert_eq!(ts_last, UnixNanos::from(30), "{order_type:?}");
        }
    }

    /// The cross-generation guard. The emitter's sender slot is shared and
    /// survives a generation, so without this check a task left over from a
    /// retired connection would emit into whatever runner is current now.
    #[test]
    fn a_context_from_a_retired_generation_emits_nothing() {
        let (ctx, mut rx, _generation, sink_dead) = a_context_on_a_live_channel(Some(1), 2);
        let event = a_submitted_event(&ctx);

        ctx.emit(|e| e.send_order_event(event));

        assert!(
            rx.try_recv().is_err(),
            "a context whose generation is no longer active must not reach the runner, even \
             though its emitter holds a live sender"
        );
        assert!(
            !sink_dead.load(Ordering::Acquire),
            "refusing to emit is not sink loss and must not retire anything"
        );
    }

    /// A context owning no generation may speak, but may not retire.
    ///
    /// `exec_context()` owns whatever generation is live when it is built, and
    /// none when none is - before the first `connect()`, and after any `stop()`,
    /// which clears it. Such a context must still emit, because `dispatch_order`
    /// swallows a websocket send failure and returns `Ok` on the contract that
    /// the reject event is the signal rather than the return value, and
    /// `ws_cmd` is `None` in exactly those two states. Gating it would delete
    /// the only signal that contract has and leave the host with silence.
    ///
    /// What it must not do is act on the witness. There is no generation to
    /// retire, the reader that would read the flag is already gone, and raising
    /// it would carry one connection's loss into the next.
    ///
    /// The channel here is deliberately closed, so a context that wrongly
    /// claimed retirement authority is caught rather than merely unobserved.
    #[test]
    fn a_context_owning_no_generation_still_emits_but_never_retires() {
        let (ctx, rx, generation, sink_dead) = a_context_on_a_live_channel(None, NO_GENERATION);
        drop(rx);

        ctx.emit(|e| e.send_order_event(a_submitted_event(&ctx)));

        assert_eq!(
            generation.load(Ordering::Acquire),
            NO_GENERATION,
            "there was no generation to retire and none may be invented"
        );
        assert!(
            !sink_dead.load(Ordering::Acquire),
            "a context owning no generation must not raise the reader's flag: the reader is \
             already gone, and the flag would contaminate the next connection"
        );
    }

    /// The terminal rule: closure observed at an emission boundary retires the
    /// generation, exactly once, clearing it before anything asynchronous.
    #[test]
    fn a_closed_receiver_retires_the_generation_once() {
        let (ctx, rx, generation, sink_dead) = a_context_on_a_live_channel(Some(1), 1);
        drop(rx);
        let event = a_submitted_event(&ctx);

        ctx.emit(|e| e.send_order_event(event));

        assert_eq!(
            generation.load(Ordering::Acquire),
            NO_GENERATION,
            "the generation is cleared before the reader is asked to stop, so a late task \
             refuses on its own rather than being raced to it"
        );
        assert!(
            sink_dead.load(Ordering::Acquire),
            "the reader owns reconnect policy and this flag is the only thing that tells it \
             the consumer is gone"
        );

        // Exactly once: a second observation finds the generation already
        // cleared, refuses at step one, and cannot re-log or re-raise.
        sink_dead.store(false, Ordering::Release);
        let again = a_submitted_event(&ctx);
        ctx.emit(|e| e.send_order_event(again));
        assert!(
            !sink_dead.load(Ordering::Acquire),
            "retirement is compare-exchanged, so only the first observer of the closure acts"
        );
    }

    #[test]
    fn reset_clears_a_poisoned_execution_mirror() {
        let mut client = test_client();
        lock_recover(&client.state, "test state").orders.insert(
            ClientOrderId::from("O-OLD"),
            OrderRecord {
                strategy_id: nautilus_model::identifiers::StrategyId::from("S-1"),
                instrument_id: InstrumentId::from("BTCUSDT.MOGWAI"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quote_quantity: false,
                status: OrderStatus::Accepted,
                venue_order_id: Some(VenueOrderId::from("V-OLD")),
                ts_last: UnixNanos::from(20),
                seen_trades: std::collections::HashSet::new(),
            },
        );
        let state = Arc::clone(&client.state);
        let poison = std::thread::spawn(move || {
            let _guard = state.lock().expect("state starts healthy");
            panic!("poison the execution mirror");
        });
        assert!(poison.join().is_err(), "the poison thread must panic");

        client
            .reset()
            .expect("reset must recover the mirror lock and clear it");
        assert!(
            lock_recover(&client.state, "test state").orders.is_empty(),
            "the prior passenger's order must not survive reset"
        );
    }

    /// Every nautilus `OrderStatus`, against both rejection origins.
    ///
    /// Written as a full enumeration rather than a couple of interesting rows
    /// because the defect this replaced was precisely a set that read as
    /// complete: `!status.is_closed()` admitted `PartiallyFilled`, `Emulated`
    /// and `Released`, none of which nautilus's own FSM will transition to
    /// `Rejected`, and a Filled-only regression passed over all three. A new
    /// `OrderStatus` variant fails the match below until its row is written.
    #[test]
    fn a_submit_rejection_admits_only_the_statuses_its_origin_supports() {
        let statuses = [
            OrderStatus::Initialized,
            OrderStatus::Denied,
            OrderStatus::Emulated,
            OrderStatus::Released,
            OrderStatus::Submitted,
            OrderStatus::Accepted,
            OrderStatus::Rejected,
            OrderStatus::Canceled,
            OrderStatus::Expired,
            OrderStatus::Triggered,
            OrderStatus::PendingUpdate,
            OrderStatus::PendingCancel,
            OrderStatus::PartiallyFilled,
            OrderStatus::Filled,
            OrderStatus::Voided,
        ];
        let mut venue_admitted = Vec::new();
        let mut transport_admitted = Vec::new();
        for status in statuses {
            for (origin, admitted) in [
                (RejectOrigin::Venue, &mut venue_admitted),
                (RejectOrigin::LocalTransport, &mut transport_admitted),
            ] {
                let (state, ctx) = a_mirrored_order(status);
                handle_exec_message_from(
                    VenueMessage::OrderRejected {
                        client_order_id: "O-1".to_owned(),
                        reason: "late refusal".to_owned(),
                        ts_event: 10,
                    },
                    &ctx,
                    origin,
                );
                let (after, ts_last) = mirrored_status(&state);
                if after == OrderStatus::Rejected && status != OrderStatus::Rejected {
                    admitted.push(status);
                } else {
                    // A refused rejection leaves both fields exactly as it
                    // found them, including the backward `ts_event`.
                    assert_eq!(
                        (status, after, ts_last),
                        (status, status, UnixNanos::from(20)),
                        "{origin:?} rejection disturbed a {status:?} record"
                    );
                }
            }
        }
        assert_eq!(
            venue_admitted,
            [
                OrderStatus::Initialized,
                OrderStatus::Submitted,
                OrderStatus::Accepted,
                OrderStatus::Triggered,
                OrderStatus::PendingUpdate,
                OrderStatus::PendingCancel,
            ],
            "the venue set must be exactly nautilus's own Rejected arms"
        );
        assert_eq!(
            transport_admitted,
            [OrderStatus::Initialized, OrderStatus::Submitted],
            "a synthesized transport reject may only close an order the venue \
             has confirmed nothing about"
        );
    }

    /// The ambiguous-send window, with its interleaving forced rather than
    /// raced.
    ///
    /// `run_ws_connection` retains a receipt for a command it queued, and
    /// aborting the writer reports that receipt undelivered - but the bytes may
    /// already have reached the venue. Here they did: the venue's acceptance is
    /// applied first, and only then does the receipt book report the submit as
    /// never sent. Driving `report_undelivered_command`, not the arm beneath
    /// it, is what pins the origin actually threaded through
    /// `synthesize_transport_reject`.
    #[test]
    fn a_transport_reject_cannot_close_an_order_the_venue_accepted() {
        fn a_submit() -> mogwai_protocol::SubmitOrder {
            mogwai_protocol::SubmitOrder {
                client_order_id: "O-1".to_owned(),
                symbol: Symbol::from("EURUSD"),
                position_id: None,
                side: mogwai_protocol::Side::Buy,
                order_type: mogwai_protocol::OrderType::Limit,
                quantity: Decimal::ONE,
                price: Some(Decimal::ONE),
                trigger_price: None,
                trail_offset: None,
                limit_offset: None,
                activation_price: None,
                reduce_only: false,
                post_only: false,
                time_in_force: mogwai_protocol::TimeInForce::Gtc,
                expire_time: None,
                link: None,
            }
        }

        let (state, ctx) = a_mirrored_order(OrderStatus::Submitted);
        handle_exec_message(
            VenueMessage::OrderAccepted {
                client_order_id: "O-1".to_owned(),
                venue_order_id: "V-1".to_owned(),
                ts_event: 30,
            },
            &ctx,
        );
        assert_eq!(mirrored_status(&state).0, OrderStatus::Accepted);
        report_undelivered_command(&ExecWsCommand::Submit(a_submit()), &ctx);
        assert_eq!(
            mirrored_status(&state),
            (OrderStatus::Accepted, UnixNanos::from(30)),
            "the venue owns this order; the receipt book's guess must not close it"
        );
        // The group fan-out reaches the same arm by its own path, so it owes
        // its own origin. A bracket whose frame was reported undelivered after
        // the venue accepted a leg must leave that leg alone too.
        report_undelivered_command(&ExecWsCommand::SubmitGroup(vec![a_submit()]), &ctx);
        assert_eq!(
            mirrored_status(&state),
            (OrderStatus::Accepted, UnixNanos::from(30)),
            "the group fan-out must carry the same origin as a bare submit"
        );
    }

    /// A locally synthesized cancel or modify refusal names the exact command
    /// it refuses, and a venue answer names none.
    ///
    /// Nautilus retires only the named command on `Some(id)` - in the order FSM
    /// and in the live manager's inflight tracking - and every pending command
    /// of the kind on `None` (nautilus@0.70, `command_refused`,
    /// `observe_order_event`). The transport path holds the
    /// command, so anything but its own id would either strand a sibling
    /// command's recovery (`None`) or misattribute the refusal (any other id).
    /// The venue arm stays `None` because the wire names no command.
    #[test]
    fn a_transport_refusal_names_the_command_it_refuses() {
        let (ctx, mut rx, _generation, _dead) = a_context_on_a_live_channel(Some(1), 1);
        mirror_an_order_of(&ctx, OrderType::Limit, OrderStatus::Accepted);
        let cancel_id = UUID4::new();
        let modify_id = UUID4::new();

        report_undelivered_command(
            &ExecWsCommand::Cancel {
                client_order_id: "O-1".to_owned(),
                command_id: cancel_id,
            },
            &ctx,
        );
        report_undelivered_command(
            &ExecWsCommand::Modify {
                client_order_id: "O-1".to_owned(),
                command_id: modify_id,
                price: Some(Decimal::ONE),
                quantity: None,
                trigger_price: None,
            },
            &ctx,
        );
        handle_exec_message(
            VenueMessage::OrderModifyRejected {
                client_order_id: "O-1".to_owned(),
                venue_order_id: None,
                reason: "venue said no".to_owned(),
                ts_event: 40,
            },
            &ctx,
        );

        let mut causations = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
                    causations.push(("cancel", event.causation_id));
                }
                ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
                    causations.push(("modify", event.causation_id));
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(
            causations,
            [
                ("cancel", Some(cancel_id)),
                ("modify", Some(modify_id)),
                ("modify", None),
            ],
            "transport refusals name their own command; venue refusals name none"
        );
    }

    /// The contract a consumer matches on, pinned so it cannot drift into
    /// prose.
    ///
    /// Nautilus's `OrderRejected` gives this adapter one free field, so an
    /// admission refusal and a business rejection reach a strategy in the same
    /// shape. The prefix is what makes them separable by an identifier rather
    /// than by the venue's wording - which is what a consumer refused to hang
    /// its quarantine path on, correctly. Changing the constant is a breaking
    /// change to that contract, and this is where that shows up.
    #[test]
    fn a_retryable_admission_refusal_is_marked_for_the_consumer() {
        assert_eq!(RETRYABLE_REJECT_PREFIX, "[retryable] ");

        let marked = mark_retryable("venue command capacity exhausted", true);
        assert!(
            marked.starts_with(RETRYABLE_REJECT_PREFIX),
            "a consumer matches the prefix, not the sentence: {marked}"
        );
        assert!(
            marked.ends_with("venue command capacity exhausted"),
            "and the venue's own reason survives it, so an operator still \
             learns which refusal it was: {marked}"
        );

        // The negative, without which the assertion above holds for a marker
        // applied to everything: a rejection the venue did not call retryable
        // passes through untouched and stays terminal.
        let business = mark_retryable("insufficient balance", false);
        assert_eq!(business, "insufficient balance");
        assert!(!business.starts_with(RETRYABLE_REJECT_PREFIX));
    }

    fn a_wire_balance(total: &str, locked: &str, free: &str) -> mogwai_protocol::Balance {
        mogwai_protocol::Balance {
            currency: "USD".to_owned(),
            total: Decimal::from_str(total).expect("a decimal literal"),
            free: Decimal::from_str(free).expect("a decimal literal"),
            locked: Decimal::from_str(locked).expect("a decimal literal"),
            held: None,
        }
    }

    /// A balance row that is consistent on the wire but not after each amount
    /// is rounded to the currency's precision must be repaired, not dropped.
    ///
    /// Nautilus upserts balances per currency, so a dropped row leaves the
    /// account holding that currency's previous balance indefinitely. USD has
    /// two decimals, so locked and free of 0.015 each round to the same value
    /// and cannot both sum to a total of 0.03 in whole cents.
    #[test]
    fn a_rounding_only_balance_mismatch_is_repaired_not_dropped() {
        let usd = Currency::from_str("USD").expect("USD is known");
        let row = balance_row(&a_wire_balance("0.03", "0.015", "0.015"), usd)
            .expect("a wire-consistent row survives rounding");
        assert_eq!(row.total.as_decimal(), Decimal::from_str("0.03").unwrap());
        assert_eq!(
            row.locked.as_decimal() + row.free.as_decimal(),
            row.total.as_decimal(),
            "the repaired row satisfies nautilus's identity"
        );

        let plain = balance_row(&a_wire_balance("100.00", "40.00", "60.00"), usd)
            .expect("an exact row converts as it always did");
        assert_eq!(plain.free.as_decimal(), Decimal::from_str("60.00").unwrap());
    }

    /// A row the venue contradicts itself on is still refused.
    ///
    /// Without this the repair above could be a blanket rewrite that
    /// fabricates a free amount for any corrupt row.
    #[test]
    fn a_wire_inconsistent_balance_is_still_refused() {
        let usd = Currency::from_str("USD").expect("USD is known");
        assert!(balance_row(&a_wire_balance("100.00", "40.00", "70.00"), usd).is_err());
    }

    /// An older capture must not roll back a newer degraded one.
    ///
    /// A degraded snapshot (a row dropped as unrepresentable) is forwarded,
    /// and the rows it did carry are the newest the host holds. It once left the ordering frontier where it was, so a whole
    /// capture of an earlier revision that reorder havoc delivered after it was
    /// admitted and overwrote those rows with older values. Ordering now moves
    /// over every forwarded frame; only establishment waits for a whole one.
    #[test]
    fn an_older_capture_does_not_roll_back_a_newer_degraded_one() {
        let mut state = ExecState::default();
        state.account.bound = Some("a".to_owned());
        let at = |revision| order("a", revision);
        assert_eq!(
            state.admit_account_snapshot(Some(&at(10)), true, true),
            Some(Admitted::Replacement)
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&at(20)), false, true),
            Some(Admitted::Degraded),
            "a degraded snapshot is still forwarded - a partial view beats none"
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&at(15)), true, true),
            None,
            "the whole capture at 15 is older than rows the host already holds"
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&at(21)), true, true),
            Some(Admitted::Whole),
            "a newer whole capture still lands - without this the test would pass \
             against a frontier that refuses everything"
        );
    }

    /// A replacement the host is predicted to refuse is not recorded as held.
    ///
    /// A cash account refuses any negative total, and a venue running an
    /// unfunded account produces one. Recording the ledger as established at
    /// enqueue made the next dial tell the venue the host held it, so no
    /// capture was offered and the old ledger's currencies stayed in the cache.
    #[test]
    fn a_replacement_the_host_will_refuse_stays_owed() {
        use nautilus_model::enums::AccountType;
        let usd = Currency::from_str("USD").expect("USD is known");
        let negative = Money::new(-5.0, usd);
        let rows = [AccountBalance::new(negative, Money::zero(usd), negative)];
        assert!(!host_applies(AccountType::Cash, &rows));
        assert!(!host_applies(AccountType::Betting, &rows));
        assert!(host_applies(AccountType::Margin, &rows));
        assert!(
            !host_applies(AccountType::Wallet, &[]),
            "a wallet's application is never predicted"
        );

        let mut state = ExecState::default();
        state.account.bound = Some("a".to_owned());
        assert_eq!(
            state.admit_account_snapshot(Some(&order("a", 1)), true, false),
            Some(Admitted::Replacement),
            "still forwarded with the flag, in case the host takes it"
        );
        assert_eq!(state.account.established, None, "but not claimed as held");
        assert_eq!(
            state.admit_account_snapshot(Some(&order("a", 1)), true, true),
            None,
            "and it still orders: the same capture is not admitted twice"
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&order("a", 2)), true, true),
            Some(Admitted::Replacement),
            "the next whole capture the host takes is the replacement"
        );
        assert_eq!(state.account.established.as_deref(), Some("a"));
    }

    fn order(ledger: &str, revision: u64) -> mogwai_protocol::SnapshotOrder {
        mogwai_protocol::SnapshotOrder {
            ledger: ledger.to_owned(),
            revision,
        }
    }

    /// The case the stamp order got wrong: a ledger replaced under the account,
    /// whose captures restart their revisions and may be stamped behind the
    /// old ledger's on another clock. The bound ledger is what admits them,
    /// and the first whole one is a replacement; the old ledger's late frames
    /// are refused whatever their revision.
    #[test]
    fn a_replaced_ledger_is_admitted_by_the_dial_and_the_old_one_refused() {
        let mut state = ExecState::default();
        state.account.bound = Some("old".to_owned());
        assert_eq!(
            state.admit_account_snapshot(Some(&order("old", 40)), true, true),
            Some(Admitted::Replacement),
            "the first whole view of a ledger is a replacement"
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&order("old", 41)), true, true),
            Some(Admitted::Whole)
        );
        state.account.bound = Some("new".to_owned());
        assert_eq!(
            state.admit_account_snapshot(Some(&order("new", 1)), false, true),
            Some(Admitted::Degraded),
            "a degraded capture of the new ledger is an upsert, not the replacement"
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&order("old", 42)), true, true),
            None,
            "a late frame of the old ledger must not roll the account back"
        );
        assert_eq!(
            state.admit_account_snapshot(Some(&order("new", 2)), true, true),
            Some(Admitted::Replacement),
            "the replacement stays owed through the degraded frame, and revision 2 \
             of the new ledger is not stale against revision 41 of the old"
        );
        assert_eq!(state.account.established.as_deref(), Some("new"));
        assert_eq!(
            state.admit_account_snapshot(None, true, true),
            None,
            "a frame naming no ledger is a preview and never reaches a bound account"
        );
    }

    /// A duplicated group refusal must still name the legs.
    ///
    /// `duplicate_prob` and `DuplicateNextFill` exist to deliver the same frame
    /// twice, so a second `AdmissionRejected` for one list is an expected
    /// arrival, not a corruption. The lookup used to remove the row, which made
    /// the second copy unattributable and sent it down the "cannot attribute"
    /// error path - a log line that reads exactly like a real attribution
    /// failure, on a duplicate that was working as designed.
    #[test]
    fn a_group_refusal_can_be_attributed_twice() {
        let mut state = ExecState::default();
        state.remember_group(
            "L-1".to_string(),
            vec![ClientOrderId::from("O-1"), ClientOrderId::from("O-2")],
        );
        let first = state.peek_group("L-1").expect("the group is remembered");
        let second = state
            .peek_group("L-1")
            .expect("a duplicated refusal finds it too");
        assert_eq!(first, second);
        assert_eq!(first.len(), 2);
        assert!(
            state.peek_group("L-2").is_none(),
            "and a list this client never sent is still unattributable"
        );
    }

    /// A group is remembered by whichever leg's link comes first, not leg 0's.
    ///
    /// A nautilus order list need not link every member, so a list whose first
    /// leg is unlinked is ordinary. Keying attribution off `orders.first()`
    /// left that list unremembered, and a refusal for it then rejected not a single leg -
    /// it fell through to the "cannot attribute" error. The selection lives in
    /// `group_id_of` precisely so it can be bitten here; the submit path around
    /// it needs a live emitter and a socket.
    #[test]
    fn the_group_id_is_taken_from_whichever_leg_carries_the_link() {
        let unlinked_first = [None, Some("L-9".to_string()), Some("L-9".to_string())];
        assert_eq!(
            group_id_of(unlinked_first.iter().map(Option::as_deref)),
            Some("L-9".to_string()),
            "an unlinked first leg must not hide the group's id"
        );
        assert_eq!(
            group_id_of([None, None]),
            None,
            "and a list with no link at all is genuinely not a group"
        );
    }

    #[test]
    fn a_failed_query_send_unregisters_its_waiter() {
        let (ws_tx, ws_rx) = unbounded_channel();
        drop(ws_rx);
        let pending = Arc::new(Mutex::new(PendingQueries::default()));
        let query = VenueQuery {
            ws_cmd: Some(ws_tx),
            pending: Arc::clone(&pending),
            timeout_secs: 1,
        };
        let request_id = "Q-1".to_string();

        let result = query.register_ws_query::<OrderStatusSnapshot, _>(
            |pending, tx| drop(pending.orders.insert(request_id.clone(), tx)),
            |pending| drop(pending.orders.remove(&request_id)),
            ExecWsCommand::QueryOrders {
                request_id: request_id.clone(),
                client_order_id: None,
                open_only: false,
            },
        );

        assert!(result.is_err());
        assert!(
            lock_recover(&pending, "pending queries").orders.is_empty(),
            "send failure must not retain a waiter"
        );
    }

    fn order_row(client: &str, venue: &str, symbol: &str) -> OrderStatusInfo {
        OrderStatusInfo {
            client_order_id: mogwai_protocol::ClientOrderId::from(client),
            venue_order_id: mogwai_protocol::VenueOrderId::from(venue),
            symbol: Symbol::from(symbol),
            position_id: None,
            side: mogwai_protocol::Side::Buy,
            order_type: mogwai_protocol::OrderType::Limit,
            time_in_force: mogwai_protocol::TimeInForce::Gtc,
            status: mogwai_protocol::WireOrderStatus::Accepted,
            quantity: Decimal::ONE,
            filled_qty: Decimal::ZERO,
            price: Some(Decimal::from(100)),
            trigger_price: None,
            ts_triggered: None,
            trail_offset: None,
            limit_offset: None,
            activation_price: None,
            reduce_only: false,
            post_only: false,
            ts_accepted: 1,
            ts_last: 1,
        }
    }

    /// A host deadline drops the awaiting future before the adapter's own
    /// timeout fires; the waiter it registered must go with it rather than
    /// stay resident until teardown.
    #[tokio::test]
    async fn a_dropped_query_future_unregisters_its_waiter() {
        let (ws_tx, mut ws_rx) = unbounded_channel();
        let pending = Arc::new(Mutex::new(PendingQueries::default()));
        let query = VenueQuery {
            ws_cmd: Some(ws_tx),
            pending: Arc::clone(&pending),
            timeout_secs: 60,
        };
        let mut fut = Box::pin(query.order_status(Some("O-1".to_owned()), false));
        assert!(
            futures_util::poll!(fut.as_mut()).is_pending(),
            "the query waits for its reply"
        );
        let ExecWsCommand::QueryOrders { request_id, .. } =
            ws_rx.try_recv().expect("the query is dispatched")
        else {
            panic!("order_status dispatched the wrong command kind")
        };
        assert!(
            lock_recover(&pending, "pending queries")
                .orders
                .contains_key(&request_id),
            "the waiter is registered while the query is pending"
        );
        drop(fut);
        assert!(
            !lock_recover(&pending, "pending queries")
                .orders
                .contains_key(&request_id),
            "dropping the awaiting future must remove its waiter"
        );
    }

    #[test]
    fn a_singular_row_is_selected_by_identity_before_instrument() {
        let instrument = InstrumentId::from("BTCUSDT.MOGWAI");
        let rows = [order_row("O-1", "V-1", "BTCUSDT")];
        let found = select_order_row(&rows, Some("O-1"), Some("V-1"), Some(instrument))
            .expect("a consistent row is usable");
        assert_eq!(found.map(|info| info.venue_order_id.as_ref()), Some("V-1"));

        assert!(
            select_order_row(&rows, None, Some("V-9"), Some(instrument))
                .expect("an absent venue id is a clean answer")
                .is_none(),
            "a venue order id the reply does not hold is absence"
        );
        let err = select_order_row(
            &rows,
            None,
            Some("V-1"),
            Some(InstrumentId::from("ETHUSDT.MOGWAI")),
        )
        .expect_err("the order exists on another instrument");
        assert!(err.to_string().contains("not the requested"), "{err}");
        let err = select_order_row(&rows, Some("O-1"), Some("V-2"), None)
            .expect_err("the row contradicts the requested venue id");
        assert!(err.to_string().contains("contradicts"), "{err}");
        let twice = [
            order_row("O-1", "V-1", "BTCUSDT"),
            order_row("O-2", "V-1", "BTCUSDT"),
        ];
        let err = select_order_row(&twice, None, Some("V-1"), None)
            .expect_err("two rows for one venue id");
        assert!(err.to_string().contains("more than one"), "{err}");
        let err = select_order_row(&rows, None, None, None).expect_err("no target");
        assert!(err.to_string().contains("neither"), "{err}");
    }

    #[tokio::test]
    async fn a_targeted_query_refuses_a_row_for_another_order() {
        let (ws_tx, mut ws_rx) = unbounded_channel();
        let pending = Arc::new(Mutex::new(PendingQueries::default()));
        let query = VenueQuery {
            ws_cmd: Some(ws_tx),
            pending: Arc::clone(&pending),
            timeout_secs: 1,
        };
        let task =
            tokio::spawn(
                async move { query.order_status(Some("O-WANTED".to_owned()), false).await },
            );
        let ExecWsCommand::QueryOrders { request_id, .. } =
            ws_rx.recv().await.expect("the query is dispatched")
        else {
            panic!("targeted order_status dispatched the wrong command kind")
        };
        let reply = lock_recover(&pending, "pending queries")
            .orders
            .remove(&request_id)
            .expect("the correlated waiter exists");
        reply
            .send(OrderStatusSnapshot {
                request_id,
                orders: vec![order_row("O-OTHER", "V-1", "BTCUSDT")],
                ts_event: 1,
            })
            .expect("the query task still owns the receiver");

        let err = task
            .await
            .expect("query task joins")
            .expect_err("a row for O-OTHER must not answer O-WANTED");
        assert!(
            err.to_string().contains("answered with a row for O-OTHER"),
            "{err}"
        );
    }

    /// A venue trailing stop's activation level survives into the nautilus
    /// report whether the trail is still dormant or already armed.
    ///
    /// Nautilus materializes an external order from
    /// `OrderStatusReport.activation_price` into its `OrderInitialized`
    /// (nautilus@0.70, `materialize_external_order_from_status_with_strategy`), so
    /// a reconstruction after a restart rebuilds the trail with the level it
    /// was submitted with. An armed trail still states its activation: once
    /// the venue has seeded the trigger, the activation is history, but the
    /// rebuilt order must carry the same history.
    #[test]
    fn a_trailing_status_row_keeps_its_activation_dormant_and_armed() {
        let instruments = Arc::new(Mutex::new(HashMap::from([(
            Symbol::from("BTCUSDT"),
            InstrumentDef {
                symbol: "BTCUSDT".into(),
                class: mogwai_protocol::InstrumentClass::Spot {
                    base: "BTC".into(),
                    quote: "USDT".into(),
                },
                price_precision: 2,
                size_precision: 8,
                price_increment: Decimal::new(1, 2),
                size_increment: Decimal::new(1, 8),
            },
        )])));
        let row = |trigger: Option<Decimal>| OrderStatusInfo {
            client_order_id: mogwai_protocol::ClientOrderId::from("O-TRAIL"),
            venue_order_id: mogwai_protocol::VenueOrderId::from("V-TRAIL"),
            symbol: Symbol::from("BTCUSDT"),
            position_id: None,
            side: mogwai_protocol::Side::Sell,
            order_type: mogwai_protocol::OrderType::TrailingStopMarket,
            time_in_force: mogwai_protocol::TimeInForce::Gtc,
            status: mogwai_protocol::WireOrderStatus::Accepted,
            quantity: Decimal::ONE,
            filled_qty: Decimal::ZERO,
            price: None,
            trigger_price: trigger,
            ts_triggered: None,
            trail_offset: Some(Decimal::from(5)),
            limit_offset: None,
            activation_price: Some(Decimal::from(105)),
            reduce_only: false,
            post_only: false,
            ts_accepted: 1,
            ts_last: 1,
        };
        let account_id = AccountId::from("MOGWAI-001");

        let dormant = order_status_report_from_info(&row(None), &instruments, account_id, 1.into())
            .expect("a dormant trailing row converts");
        assert_eq!(
            dormant.activation_price,
            Some(nautilus_model::types::Price::from("105.00"))
        );
        assert_eq!(
            dormant.trigger_price, None,
            "a dormant trail has no trigger yet"
        );

        let armed = order_status_report_from_info(
            &row(Some(Decimal::from(103))),
            &instruments,
            account_id,
            1.into(),
        )
        .expect("an armed trailing row converts");
        assert_eq!(
            armed.activation_price,
            Some(nautilus_model::types::Price::from("105.00"))
        );
        assert_eq!(
            armed.trigger_price,
            Some(nautilus_model::types::Price::from("103.00"))
        );
    }
}
