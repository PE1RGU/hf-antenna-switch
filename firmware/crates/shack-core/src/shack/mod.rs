//! Shack interface logic. Call [`Shack::tick`] every [`TICK`] ms from the main loop.
//!
//! [`Shack`] is the state machine of the interface. The host port
//! (host-protocol.md) and the display are submodules; they add methods to the same
//! `Shack` type.
//!
//! Rules implemented here (design-log.md, hardware/unit/verify):
//! - F1: expander outputs written before its configuration, at start-up and after every expander reset.
//! - LATCH_CLR: one edge, once, after the start-up self-test. Not again after a later fault (cause unknown).
//! - WDI: toggled from the main loop only (system-verification rule 6), every tick.
//! - Handshake for R2 and R3 (D-63, link-protocol.md 5.1): PERMIT only while the box reports the permit.
//! - F14: at TX end, inhibit first, then wait for TX sense inactive and at least 100 ms, then TxEnd.
//! - Link lost: drop every permit and key at once; the box keeps K0 (F13); TxEnd after the link returns.
//!
//! # TX handshake of R2 and R3
//!
//! Each of R2 and R3 has a [`TxState`]. The moves are:
//!
//! | From | To | When |
//! |---|---|---|
//! | Idle | Requesting | `set_tx(on)` with the link up: TxRequest queued |
//! | Requesting | Permitted | The box Status shows permit bit k: PERMIT_Rk on in the same tick |
//! | Requesting, Permitted | Ending | `set_tx(off)`, host time-out, TxRequest refused, permit lost or link lost: PERMIT_Rk and KEY_Rk off in the same tick |
//! | Ending | Releasing | Link up, TX sense inactive, at least 100 ms since the inhibit (F14): TxEnd queued |
//! | Releasing | Idle | The box Status shows permit bit k = 0 |
//! | Releasing | Ending | Link lost or TxEnd refused: TxEnd again after the F14 wait |
//!
//! PERMIT_Rk is on only in `Permitted`, and only while the box reports permit bit k.
//! R1 has no handshake: K0 of R1 follows the PTT loop in hardware, and PERMIT_R1
//! follows the box status (C-1).

mod display;
pub use display::{AUTO_CARDS_MS, AUTO_FLOW_MS, ROWS_PER_TICK, TEST_PATTERN_MS};
mod host;

use crate::board::{EXPANDER_ADDR, ExpPin, exp, expander_config};
use crate::config::{CONFIG_MAX, Config};
use crate::hw::ShackHw;
use heapless::Deque;
use host_proto::{SelfTestItem, SelfTestState};
use link_proto::frame::MAX_WIRE;
use link_proto::shack_link::{Event as LinkEvent, ShackLink};
use link_proto::{Command, Decoder, Ms, Radio, Reply, ResultCode, Route, Status};
use pca9539::Pca9539;

/// Main loop period. Inputs are polled at this rate (D-83).
pub const TICK: Ms = 10;
/// F14: minimum time from the inhibit to 'end'.
pub const TX_END_MIN_WAIT: Ms = 100;
/// Stored settings are saved this long after the last change.
pub const CONFIG_SAVE_DELAY: Ms = 2000;
/// F14 plausibility: keyed this long without TX sense flags the port.
pub const TX_SENSE_PLAUSIBLE: Ms = 500;
/// F15 (D-188): TX sense without the permit for this long raises the alarm.
pub const TX_NOPERMIT_DEBOUNCE: Ms = 50;
/// Self-test: the expander must answer this long after the first tick (the
/// supervisor holds it in reset for td, 300 ms at most).
pub const SELFTEST_EXPANDER_WAIT: Ms = 1000;
/// Self-test: kick this long before the watchdog step, so the supervisor timer
/// restarts from a known kick. After an external reset the expander can answer
/// on the first tick while the supervisor still runs from before the reset.
pub const SELFTEST_PRIME: Ms = 50;
/// Self-test: the supervisor trip must not come earlier than this after the last
/// WDI kick (TPS3823 time-out 0.9 s at least, C-19).
pub const SELFTEST_WDT_MIN: Ms = 500;
/// Self-test: the supervisor must trip within this time after the last kick
/// (time-out 2.5 s at most).
pub const SELFTEST_WDT_MAX: Ms = 3000;
/// F15: no alarm this long after the permit went off: the normal RF tail after an
/// inhibit (F14). To review with the measured inhibit response (M-12).
pub const TX_NOPERMIT_GRACE: Ms = 500;
/// D-221: this many failed expander reads in a row count as a lost expander. A
/// single failed read is a bus error (seen on the bench with the display wiring);
/// a reset expander NACKs on every read, so it is still found within 20 ms. A
/// configuration that reads back different twice in one tick (the reset
/// signature) counts at once; once only, it is a disturbed read.
pub const EXPANDER_FAIL_LIMIT: u8 = 3;

const EXPANDER: Pca9539 = Pca9539::new(EXPANDER_ADDR);
/// DevKit-RUST-1 parts on the board I2C bus: SHTC3 and the IMU (D-83).
const SHTC3_ADDR: u8 = 0x70;
const IMU_ADDR: u8 = 0x68;
const KEYS: [ExpPin; 3] = [exp::KEY_R1, exp::KEY_R2, exp::KEY_R3];
const TX_SENSE: [ExpPin; 3] = [exp::R1_TX, exp::R2_TX, exp::R3_TX];

/// TX state of R2 and R3 (R1 uses the hardware PTT loop).
///
/// The handshake follows link-protocol.md 5.1 (D-63). See the module docs for the
/// diagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxState {
    /// No TX wanted. K0 released, no permit.
    Idle,
    /// TxRequest sent, no permit yet.
    Requesting,
    /// Box reports the permit; PERMIT is on.
    Permitted,
    /// Inhibited at `since`; waiting for the F14 conditions before TxEnd.
    Ending {
        /// Time of the inhibit, in ms. TxEnd goes no earlier than
        /// `since + TX_END_MIN_WAIT`.
        since: Ms,
    },
    /// TxEnd sent; waiting for the box to drop the permit.
    Releasing,
}

/// Something that happened in a tick, for the log or the host.
///
/// [`Shack::tick`] queues events; [`Shack::take_event`] takes them out, oldest
/// first. The queue holds 16; when it is full, the oldest event is dropped. The
/// host also gets each event as a `!` line (host-protocol.md section 6), except
/// [`Event::VersionMismatch`], which comes as a `#` log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The expander answered and is set up (F1 order). Inputs are valid from now on.
    ExpanderReady,
    /// Expander did not answer or was reset: all outputs off, set up again.
    ExpanderLost,
    /// The box answered Hello with the same protocol version.
    LinkUp,
    /// No valid answer from the box for 300 ms (link-protocol.md 6). All permits
    /// and keys are off.
    LinkLost,
    /// The box speaks another link protocol version: no commands are sent.
    VersionMismatch,
    /// The box refused a command (Poll and Hello not included).
    Refused {
        /// The refused command.
        cmd: Command,
        /// The result code from the box (link-protocol.md 4.1).
        result: ResultCode,
    },
    /// The box dropped a permit that the shack still used.
    PermitLost(Radio),
    /// F14 plausibility: keyed with the permit, but TX sense stays inactive.
    TxSenseFault(Radio),
    /// F15 (D-188): the radio transmits without its permit (TX sense active while
    /// inhibited): no TX INH input, or a wiring fault. A warning only.
    TxWithoutPermit(Radio),
    /// Expander lost after start-up: the fault latch is likely set. TX blocked until cleared (C-2).
    Fault,
    /// Host keep-alive missed: TX ended, keys released (host-protocol.md section 8).
    HostTimeout,
    /// The power-up self-test ended (pass or fail).
    SelfTest(SelfTestState),
    /// The power-up self-test found something unexpected that does not block TX.
    SelfTestWarn(SelfTestItem),
}

/// Result of one expander read (D-221).
enum ExpRead {
    /// Configuration as written; the inputs.
    Ok(Inputs),
    /// The configuration reads back at other values: the expander was reset.
    Reset,
    /// The transfer failed (NACK or bus error).
    Error,
}

/// Where the power-up self-test is (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelfTestStep {
    /// Waiting for the expander after power-up.
    WaitExpander,
    /// Kicks on until `until`, then the watchdog step (SELFTEST_PRIME).
    Prime { until: Ms },
    /// No WDI kicks since `since`: the supervisor must trip.
    Watchdog { since: Ms },
    /// Tripped at `since`; kicks again; waiting for the expander to come back.
    Recover { since: Ms },
    /// Failed: kicks off until the supervisor trips and sets the fault latch
    /// (FW-3), at most until `since` + SELFTEST_WDT_MAX.
    Trip { since: Ms },
    /// Passed or failed.
    Done,
}

/// Why a request from the host or the main loop was refused at once.
///
/// These are local checks. The box still checks every command it gets, and a
/// refusal from the box comes later as [`Event::Refused`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The box link is down, so the request cannot go to the box.
    LinkDown,
    /// R1 has no handshake; R2 and R3 only.
    NotForR1,
    /// The radio is transmitting or ending (F13 on the shack side).
    TxBusy,
    /// The command queue to the box (8 commands) is full. Try again later.
    QueueFull,
}

/// Expander inputs, decoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inputs {
    /// TX sense per radio (index 0 = R1): `true` = the radio transmits.
    pub tx_sense: [bool; 3],
    /// Bit 0 = BAND A ... bit 3 = BAND D.
    pub band: u8,
    /// KILL switch pressed.
    pub kill: bool,
    /// SAFE latch set: TX blocked in hardware until the RESET button.
    pub latched: bool,
}

impl Inputs {
    fn from_word(w: u16) -> Self {
        let b = |p: ExpPin| w & (1 << p.bit) != 0;
        Inputs {
            tx_sense: TX_SENSE.map(b),
            band: [exp::BAND_A, exp::BAND_B, exp::BAND_C, exp::BAND_D]
                .iter()
                .enumerate()
                .fold(0, |acc, (i, p)| acc | (b(*p) as u8) << i),
            kill: b(exp::KILL_S),
            latched: b(exp::LATCHED),
        }
    }
}

/// Why the MCU started (FW-1). The target reads it from the chip.
///
/// The SAFE latch is set only by a power-up (POR_N, D-84). After a reset of the
/// MCU alone the latch can be clear, so the latch check of the self-test means
/// nothing then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BootCause {
    /// Power-up or the DevKit EN pin: the full self-test.
    #[default]
    PowerOn,
    /// A reset from outside with the board powered: espflash, USB. The latch
    /// check is skipped and reported as a warning; the rest of the self-test runs.
    External,
    /// Any other reset (internal watchdog, panic, brown-out, unknown): the full
    /// self-test, so a clear latch fails it and needs a power cycle.
    Other,
}

/// The shack interface state machine.
///
/// Make one with [`Shack::new`] and call [`Shack::tick`] every 10 ms. Requests
/// (`set_route`, `set_tx`, `set_key`...) only record what is wanted. The next tick
/// checks the conditions and sets the outputs. The host port calls the same
/// requests from its text commands.
pub struct Shack {
    expander_ready: bool,
    latch_cleared: bool,
    /// First tick, for the self-test time-outs.
    boot_at: Option<Ms>,
    /// Why the MCU started (FW-1).
    boot: BootCause,
    selftest: SelfTestState,
    selftest_step: SelfTestStep,
    /// WDI kicks on (off only in the watchdog step of the self-test).
    kick: bool,
    wdi: bool,
    exp_written: Option<u16>,
    /// D-221: failed expander reads in a row.
    exp_fail: u8,
    /// D-221: failed expander reads since power-up, for the diag line.
    i2c_errors: u32,
    inputs: Option<Inputs>,
    safe_lost: bool,
    link: ShackLink,
    decoder: Decoder,
    status: Option<Status>,
    tx: [TxState; 3],
    want_tx: [bool; 3],
    want_key: [bool; 3],
    permit_out: [bool; 3],
    keyed_since: [Option<Ms>; 3],
    sense_fault: [bool; 3],
    /// F15: when the permit last went off, per radio (0 at power-up).
    permit_off_at: [Ms; 3],
    /// F15: TX sense without permit since, and whether it is already reported.
    nopermit_since: [Option<Ms>; 3],
    nopermit: [bool; 3],
    route_r1_pending: bool,
    sw_stop: bool,
    pending: Deque<Command, 8>,
    events: Deque<Event, 16>,
    fault_known: bool,
    host: host::HostPort,
    /// The SAFE latch was clear at least once since power-up (Safe stop cause).
    ever_unlatched: bool,
    /// Stored settings (host-protocol.md 8a).
    config: Config,
    config_loaded: bool,
    /// Time of the last unsaved change.
    config_dirty: Option<Ms>,
    /// Send the stored route of R1..R3 and the bias (index 3) once the box is ready
    /// (after each link up, and each time the box is ready again). An item stays
    /// set while it cannot go yet (radio still in TX, queue full).
    restore: [bool; 4],
    display: display::Display,
}

impl Default for Shack {
    fn default() -> Self {
        Self::new()
    }
}

impl Shack {
    /// A new interface at power-up: expander not set up, link down, every permit
    /// and key off, SAFE assumed lost until the first tick reads it.
    pub fn new() -> Self {
        Shack {
            expander_ready: false,
            latch_cleared: false,
            boot_at: None,
            boot: BootCause::PowerOn,
            selftest: SelfTestState::Running,
            selftest_step: SelfTestStep::WaitExpander,
            kick: true,
            wdi: false,
            exp_written: None,
            exp_fail: 0,
            i2c_errors: 0,
            inputs: None,
            safe_lost: true,
            link: ShackLink::new(),
            decoder: Decoder::new(),
            status: None,
            tx: [TxState::Idle; 3],
            want_tx: [false; 3],
            want_key: [false; 3],
            permit_out: [false; 3],
            keyed_since: [None; 3],
            sense_fault: [false; 3],
            permit_off_at: [0; 3],
            nopermit_since: [None; 3],
            nopermit: [false; 3],
            route_r1_pending: false,
            sw_stop: false,
            pending: Deque::new(),
            events: Deque::new(),
            fault_known: false,
            host: host::HostPort::new(),
            ever_unlatched: false,
            config: Config::default(),
            config_loaded: false,
            config_dirty: None,
            restore: [false; 4],
            display: display::Display::new(),
        }
    }

    /// As [`Shack::new`], after a start for this reason (FW-1).
    pub fn with_boot(boot: BootCause) -> Self {
        Shack {
            boot,
            ..Shack::new()
        }
    }

    // ---------------------------------------------------------------- requests

    /// Queue a route change for `radio` to the box.
    ///
    /// Refused while that radio is not [`TxState::Idle`] (F13 on the shack side).
    /// For R1, PERMIT_R1 stays off from now until the box answers (C-1). The box
    /// checks the route (H1 to H4) and the result comes as a reply.
    pub fn set_route(&mut self, radio: Radio, route: Route) -> Result<(), Refusal> {
        if self.tx[radio.index()] != TxState::Idle {
            return Err(Refusal::TxBusy);
        }
        self.queue(Command::SetRoute { radio, route })?;
        if radio == Radio::R1 {
            self.route_r1_pending = true;
        }
        Ok(())
    }

    /// Ask for (or end) TX on R2 or R3.
    ///
    /// `on = true` starts the handshake on the next tick (D-63). `on = false` ends
    /// TX the F14 way and also releases the key. Ending is always allowed, also
    /// with the link down.
    pub fn set_tx(&mut self, radio: Radio, on: bool) -> Result<(), Refusal> {
        if radio == Radio::R1 {
            return Err(Refusal::NotForR1);
        }
        if on && !self.link.is_up() {
            return Err(Refusal::LinkDown);
        }
        self.want_tx[radio.index()] = on;
        if !on {
            self.want_key[radio.index()] = false;
        }
        Ok(())
    }

    /// Key the radio through the interface. Takes effect only while its permit is out.
    ///
    /// The key is a wish: KEY_Rk goes high on the expander only when PERMIT_Rk is
    /// out, and the hardware gates it by the permit as well.
    pub fn set_key(&mut self, radio: Radio, on: bool) {
        self.want_key[radio.index()] = on;
    }

    /// Queue a bias-T change to the box: `mask` is the set of columns with the
    /// bias-T on.
    pub fn set_bias(&mut self, mask: link_proto::ColMask) -> Result<(), Refusal> {
        self.queue(Command::SetBias(mask))
    }

    /// Software stop: opens the SAFE loop (SW_STOP_N low). Release does not clear the latch.
    pub fn software_stop(&mut self, on: bool) {
        self.sw_stop = on;
    }

    // ---------------------------------------------------------------- state

    /// The box link is up (Hello answered, no time-out).
    pub fn link_up(&self) -> bool {
        self.link.is_up()
    }

    /// The last Status from the box. `None` before the first one and after a link loss.
    pub fn box_status(&self) -> Option<&Status> {
        self.status.as_ref()
    }

    /// The expander inputs of the last tick. `None` while the expander is not ready.
    pub fn inputs(&self) -> Option<&Inputs> {
        self.inputs.as_ref()
    }

    /// No SAFE loop current at the last tick (GPIO21 high).
    pub fn safe_lost(&self) -> bool {
        self.safe_lost
    }

    /// TX state of `radio`. Always [`TxState::Idle`] for R1 (no handshake).
    pub fn tx_state(&self, radio: Radio) -> TxState {
        self.tx[radio.index()]
    }

    /// PERMIT line of `radio` as driven now.
    pub fn permit(&self, radio: Radio) -> bool {
        self.permit_out[radio.index()]
    }

    /// Failed expander reads since power-up (D-221). Each one is a bus error or
    /// part of a lost expander.
    pub fn i2c_errors(&self) -> u32 {
        self.i2c_errors
    }

    /// Take the oldest queued [`Event`], or `None` when there is none.
    pub fn take_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    // ---------------------------------------------------------------- main loop

    /// Run one pass of the main loop. Call it every [`TICK`] ms with the present
    /// time `now` in ms (from power-up; it must not go back).
    ///
    /// The order of the steps is in the crate docs. The call never blocks: the
    /// display, the link and the flash each do a short step per tick.
    pub fn tick<H: ShackHw>(&mut self, now: Ms, hw: &mut H) {
        self.pass(now, hw);
        // Kick the supervisor from the main loop only, after the checks of the pass
        // (D-59 rule 1). A pass that hangs or panics gives no kick, so the
        // supervisor sets the fault latch and every radio is inhibited in hardware.
        // The self-test stops the kicks on purpose to see the supervisor trip.
        if self.kick {
            self.wdi = !self.wdi;
            hw.set_wdi(self.wdi);
        }
    }

    /// The work of one tick, before the watchdog kick. Returns early when the
    /// expander is not ready.
    fn pass<H: ShackHw>(&mut self, now: Ms, hw: &mut H) {
        self.safe_lost = hw.safe_lost();
        self.load_config(hw);
        let boot_at = *self.boot_at.get_or_insert(now);
        self.self_test_trip_end(now, false);

        if !self.expander_ready {
            // F1: `init` writes the output word before the configuration.
            if EXPANDER
                .init(hw.i2c(), self.exp_word(), expander_config())
                .is_err()
            {
                self.self_test_no_expander(now, boot_at);
                // No expander: TX stays off; the host still gets answers.
                self.host_rx(now, hw);
                self.host_tx(hw);
                // Settings changed from the host are saved without the expander too.
                self.save_config(now, hw);
                return;
            }
            self.expander_ready = true;
            self.exp_written = Some(self.exp_word());
            self.event(Event::ExpanderReady);
            self.self_test_expander_up(now, hw);
        }
        let read = match self.read_expander(hw) {
            ExpRead::Error => {
                self.i2c_errors = self.i2c_errors.saturating_add(1);
                self.exp_fail = self.exp_fail.saturating_add(1);
                if self.exp_fail < EXPANDER_FAIL_LIMIT {
                    // D-221: a bus error. Keep the outputs as written and skip the
                    // rest of this pass; the next tick reads again.
                    self.host_rx(now, hw);
                    self.host_tx(hw);
                    self.save_config(now, hw);
                    return;
                }
                None
            }
            ExpRead::Reset => None,
            ExpRead::Ok(i) => {
                self.exp_fail = 0;
                Some(i)
            }
        };
        match read {
            Some(i) => {
                self.ever_unlatched |= !i.latched;
                self.inputs = Some(i);
                if let SelfTestStep::Prime { until } = self.selftest_step
                    && now >= until
                {
                    // The last kick was one tick ago: the time-out counts from it.
                    self.kick = false;
                    self.selftest_step = SelfTestStep::Watchdog { since: now };
                }
                if let SelfTestStep::Watchdog { since } = self.selftest_step
                    && now - since > SELFTEST_WDT_MAX
                {
                    self.self_test_fail(now, SelfTestItem::Watchdog);
                }
            }
            None => {
                // FW-3: the supervisor tripped, so the fault latch is set.
                self.self_test_trip_end(now, true);
                if let SelfTestStep::Prime { .. } = self.selftest_step {
                    // The supervisor tripped from its time before our kicks (an
                    // external reset): wait for the expander again, from now.
                    self.selftest_step = SelfTestStep::WaitExpander;
                    self.boot_at = Some(now);
                }
                if let SelfTestStep::Watchdog { since } = self.selftest_step {
                    // The supervisor tripped: RESET_N reset the expander.
                    self.kick = true;
                    if now - since < SELFTEST_WDT_MIN {
                        self.self_test_fail(now, SelfTestItem::Watchdog);
                    } else {
                        self.selftest_step = SelfTestStep::Recover { since: now };
                    }
                }
                self.expander_ready = false;
                self.exp_written = None;
                self.exp_fail = 0;
                self.inputs = None;
                self.drop_all(hw);
                self.display.lost();
                self.event(Event::ExpanderLost);
                if self.latch_cleared && !self.fault_known {
                    self.fault_known = true;
                    self.event(Event::Fault);
                }
                self.host_rx(now, hw);
                self.host_tx(hw);
                // Settings changed from the host are saved without the expander too.
                self.save_config(now, hw);
                return;
            }
        }

        // Box link: decode replies, then check the 300 ms link time-out.
        while let Some(b) = hw.uart_read() {
            if let Some(Ok(f)) = self.decoder.push::<Reply>(b)
                && let Some(e) = self.link.receive(now, f)
            {
                self.on_link(now, e);
            }
        }
        if let Some(e) = self.link.check_timeout(now) {
            self.on_link(now, e);
        }

        self.host_rx(now, hw);
        self.host_keep_alive(now);
        self.restore_step();
        for r in [Radio::R2, Radio::R3] {
            self.step_tx(now, r);
        }
        // One command at a time: the next one waits for the answer to the last.
        if self.link.is_up()
            && !self.link.busy()
            && let Some(c) = self.pending.pop_front()
        {
            let _ = self.link.submit(c);
        }
        if let Some(f) = self.link.transmit(now) {
            let mut buf = [0u8; MAX_WIRE];
            let n = f.encode(&mut buf);
            hw.uart_write(&buf[..n]);
        }
        self.apply_outputs(now, hw);
        self.host_tx(hw);
        self.display_step(now, hw);
        self.save_config(now, hw);
    }

    // ---------------------------------------------------------------- self-test

    /// The power-up self-test result so far.
    pub fn self_test(&self) -> SelfTestState {
        self.selftest
    }

    /// The expander does not answer: time-outs of the self-test.
    fn self_test_no_expander(&mut self, now: Ms, boot_at: Ms) {
        let late = match self.selftest_step {
            SelfTestStep::WaitExpander => now - boot_at > SELFTEST_EXPANDER_WAIT,
            SelfTestStep::Recover { since } => now - since > SELFTEST_EXPANDER_WAIT,
            _ => false,
        };
        if late {
            self.self_test_fail(now, SelfTestItem::Expander);
        }
    }

    /// The expander answers (first time, or back after the watchdog trip).
    fn self_test_expander_up<H: ShackHw>(&mut self, now: Ms, hw: &mut H) {
        match self.selftest_step {
            SelfTestStep::WaitExpander => {
                let ExpRead::Ok(i) = self.read_expander(hw) else {
                    return;
                };
                // POR_N holds the SAFE latch set at power-up (D-84). After an
                // external reset of the MCU alone the latch can be clear: no test
                // then, but a warning, so the log shows it was not checked (FW-1).
                if !i.latched {
                    if self.boot != BootCause::External {
                        return self.self_test_fail(now, SelfTestItem::Latch);
                    }
                    self.event(Event::SelfTestWarn(SelfTestItem::Latch));
                }
                for r in Radio::ALL {
                    if i.tx_sense[r.index()] {
                        self.event(Event::SelfTestWarn(SelfTestItem::TxSense(r)));
                    }
                }
                for addr in [SHTC3_ADDR, IMU_ADDR] {
                    if embedded_hal::i2c::I2c::write(hw.i2c(), addr, &[]).is_err() {
                        self.event(Event::SelfTestWarn(SelfTestItem::I2c(addr)));
                    }
                }
                self.selftest_step = SelfTestStep::Prime {
                    until: now + SELFTEST_PRIME,
                };
            }
            SelfTestStep::Recover { .. } => {
                // The expander answers again, so RESET_N is high: the latch takes
                // the edge. The one LATCH_CLR edge of the start-up (D-59 rule 2).
                // After a later reset the host must use `clearfault` (C-2).
                hw.set_latch_clr(true);
                hw.set_latch_clr(false);
                self.latch_cleared = true;
                self.selftest = SelfTestState::Pass;
                self.selftest_step = SelfTestStep::Done;
                self.event(Event::SelfTest(SelfTestState::Pass));
            }
            _ => {}
        }
    }

    /// The self-test failed: no LATCH_CLR edge, so the fault latch keeps TX_EN low
    /// in hardware until a power cycle.
    ///
    /// FW-3: after a reset of the MCU alone the fault latch can still be clear from
    /// the last power-up. So the kicks stop once: the supervisor trips and RESET_N
    /// sets the fault latch, which then holds TX_EN low in hardware. A watchdog
    /// fail cannot use the supervisor, so it keeps the kicks on.
    fn self_test_fail(&mut self, now: Ms, item: SelfTestItem) {
        self.selftest = SelfTestState::Fail(item);
        if item == SelfTestItem::Watchdog {
            self.kick = true;
            self.selftest_step = SelfTestStep::Done;
        } else {
            self.kick = false;
            self.selftest_step = SelfTestStep::Trip { since: now };
            self.host
                .log("self-test fail: supervisor trip sets the fault latch");
        }
        self.event(Event::SelfTest(self.selftest));
    }

    /// End of the FW-3 trip: kicks on again. The fault latch stays set: no
    /// LATCH_CLR edge after a fail.
    fn self_test_trip_end(&mut self, now: Ms, tripped: bool) {
        if let SelfTestStep::Trip { since } = self.selftest_step
            && (tripped || now - since > SELFTEST_WDT_MAX)
        {
            self.kick = true;
            self.selftest_step = SelfTestStep::Done;
        }
    }

    fn load_config<H: ShackHw>(&mut self, hw: &mut H) {
        if self.config_loaded {
            return;
        }
        self.config_loaded = true;
        let mut buf = [0u8; CONFIG_MAX];
        let n = hw.config_load(&mut buf).min(CONFIG_MAX);
        match Config::decode(&buf[..n]) {
            Some(c) => self.config = c,
            None => self.host.log("stored settings not found, defaults used"),
        }
        self.display.sel = self.config.page;
    }

    pub(super) fn config_changed(&mut self, now: Ms) {
        self.config_dirty = Some(now);
    }

    /// Save 2 s after the last change: a burst of commands gives one flash write.
    fn save_config<H: ShackHw>(&mut self, now: Ms, hw: &mut H) {
        if self
            .config_dirty
            .is_some_and(|t| now.saturating_sub(t) >= CONFIG_SAVE_DELAY)
        {
            let mut buf = [0u8; CONFIG_MAX];
            let n = self.config.encode(&mut buf);
            hw.config_save(&buf[..n]);
            self.config_dirty = None;
        }
    }

    /// After a link up, once the box is ready: send the stored routes and bias that
    /// differ from what the box reports. The box checks them like any command.
    fn restore_step(&mut self) {
        let Some(s) = self.status.filter(|s| s.flags.ready) else {
            return;
        };
        if !self.link.is_up() {
            return;
        }
        for r in Radio::ALL {
            let i = r.index();
            let want = self.config.routes[i];
            if self.restore[i] {
                self.restore[i] = want != Route::default()
                    && s.routes[i] != want
                    && self.set_route(r, want).is_err();
            }
        }
        if self.restore[3] {
            self.restore[3] =
                self.config.bias != s.bias_en && self.set_bias(self.config.bias).is_err();
        }
    }

    /// The stored settings in use (names, routes, bias, page).
    pub fn config(&self) -> &Config {
        &self.config
    }

    fn read_expander<H: ShackHw>(&mut self, hw: &mut H) -> ExpRead {
        let Ok(cfg) = EXPANDER.read_config(hw.i2c()) else {
            return ExpRead::Error;
        };
        if cfg != expander_config() {
            // D-221: read it again before calling it a reset. A disturbed read
            // reads right the second time; a reset or changed register does not.
            match EXPANDER.read_config(hw.i2c()) {
                Ok(c) if c == expander_config() => {
                    self.i2c_errors = self.i2c_errors.saturating_add(1);
                }
                Ok(_) => return ExpRead::Reset,
                Err(_) => return ExpRead::Error,
            }
        }
        match EXPANDER.read_inputs(hw.i2c()) {
            Ok(w) => ExpRead::Ok(Inputs::from_word(w)),
            Err(_) => ExpRead::Error,
        }
    }

    fn on_link(&mut self, now: Ms, e: LinkEvent) {
        match e {
            LinkEvent::Up(_) => {
                self.restore = [true; 4];
                self.event(Event::LinkUp);
            }
            LinkEvent::VersionMismatch(_) => self.event(Event::VersionMismatch),
            LinkEvent::Lost { .. } => {
                // Without a status, permit_wanted() is false for all radios, so
                // apply_outputs() drops every permit in this tick. Each radio that
                // was in the handshake goes to Ending: TxEnd after the link is back.
                self.status = None;
                self.pending.clear();
                self.route_r1_pending = false;
                for i in 0..3 {
                    self.want_tx[i] = false;
                    self.want_key[i] = false;
                    if !matches!(self.tx[i], TxState::Idle | TxState::Ending { .. }) {
                        self.tx[i] = TxState::Ending { since: now };
                    }
                }
                self.event(Event::LinkLost);
            }
            LinkEvent::Reply { cmd, status } => self.on_reply(now, cmd, status),
        }
    }

    fn on_reply(&mut self, now: Ms, cmd: Command, status: Status) {
        // The box came back ready (after KILL, a stop or an expander reset): its
        // relays are off, so send the stored routes and bias again.
        if status.flags.ready && !self.status.is_some_and(|s| s.flags.ready) {
            self.restore = [true; 4];
        }
        self.status = Some(status);
        let ok = status.result == ResultCode::Ok;
        // Keep the stored settings equal to what the box accepted: the command, not
        // the read-back in this answer. The box answers at once and switches after
        // (36 to 48 ms), so this read-back still shows the old relays.
        match cmd {
            Command::SetRoute { radio, route } if ok => {
                let i = radio.index();
                if self.config.routes[i] != route {
                    self.config.routes[i] = route;
                    self.config_changed(now);
                }
            }
            Command::SetBias(mask) if ok && self.config.bias != mask => {
                self.config.bias = mask;
                self.config_changed(now);
            }
            _ => {}
        }
        match cmd {
            Command::SetRoute {
                radio: Radio::R1, ..
            } => self.route_r1_pending = false,
            Command::TxRequest(r) if !ok => {
                self.tx[r.index()] = TxState::Ending { since: now };
                self.want_tx[r.index()] = false;
            }
            Command::TxEnd(r) if !ok => self.tx[r.index()] = TxState::Ending { since: now },
            _ => {}
        }
        if !ok && !matches!(cmd, Command::Poll | Command::Hello { .. }) {
            self.event(Event::Refused {
                cmd,
                result: status.result,
            });
        }
        // Follow the permit bits in the Status (link-protocol.md 5.1).
        for r in [Radio::R2, Radio::R3] {
            let i = r.index();
            match self.tx[i] {
                TxState::Requesting if status.permit(r) => self.tx[i] = TxState::Permitted,
                TxState::Permitted if !status.permit(r) => {
                    self.tx[i] = TxState::Ending { since: now };
                    self.want_tx[i] = false;
                    self.event(Event::PermitLost(r));
                }
                TxState::Releasing if !status.permit(r) => self.tx[i] = TxState::Idle,
                _ => {}
            }
        }
    }

    /// Move the handshake of `r` on by local conditions (request, end, F14 wait).
    /// Moves caused by the box reply are in `on_reply`.
    fn step_tx(&mut self, now: Ms, r: Radio) {
        let i = r.index();
        let up = self.link.is_up();
        match self.tx[i] {
            TxState::Idle if self.want_tx[i] && up => {
                if self.queue(Command::TxRequest(r)).is_ok() {
                    self.tx[i] = TxState::Requesting;
                }
            }
            TxState::Requesting | TxState::Permitted if !self.want_tx[i] => {
                self.tx[i] = TxState::Ending { since: now };
            }
            TxState::Ending { since } => {
                let sense = self.inputs.is_some_and(|x| x.tx_sense[i]);
                if up
                    && !sense
                    && now.saturating_sub(since) >= TX_END_MIN_WAIT
                    && self.queue(Command::TxEnd(r)).is_ok()
                {
                    self.tx[i] = TxState::Releasing;
                }
            }
            _ => {}
        }
    }

    /// Permit per radio from the present state.
    fn permit_wanted(&self, r: Radio) -> bool {
        if self.selftest != SelfTestState::Pass {
            return false;
        }
        let Some(s) = self.status.filter(|_| self.link.is_up()) else {
            return false;
        };
        match r {
            // R1 keys K0 by the PTT loop. Permit while the box is ready, R1 has a terminated
            // TX column, and no R1 route change is pending or running.
            Radio::R1 => {
                let tx = s.routes[0].tx;
                s.flags.ready
                    && !s.flags.switching
                    && !self.route_r1_pending
                    && tx != link_proto::Col::None
                    && s.k1.contains(tx)
            }
            _ => self.tx[r.index()] == TxState::Permitted && s.permit(r),
        }
    }

    /// The expander output word for the present state: software stop, keys (only
    /// with the permit out) and the display pins.
    fn exp_word(&self) -> u16 {
        let mut w = 0u16;
        if !self.sw_stop {
            w |= 1 << exp::SW_STOP_N.bit;
        }
        for (i, k) in KEYS.iter().enumerate() {
            if self.permit_out[i] && self.want_key[i] {
                w |= 1 << k.bit;
            }
        }
        w | self.display.exp_bits()
    }

    fn apply_outputs<H: ShackHw>(&mut self, now: Ms, hw: &mut H) {
        let want = Radio::ALL.map(|r| self.permit_wanted(r));
        // Inhibit first: permits that go off, then the expander, then permits that go on.
        // So a radio is inhibited before anything else changes, and a key never
        // goes high before its permit is out.
        for r in Radio::ALL {
            if self.permit_out[r.index()] && !want[r.index()] {
                hw.set_permit(r, false);
                self.permit_out[r.index()] = false;
                self.permit_off_at[r.index()] = now;
            }
        }
        let w = self.exp_word();
        if self.exp_written != Some(w) && EXPANDER.write_outputs(hw.i2c(), w).is_ok() {
            self.exp_written = Some(w);
        }
        for r in Radio::ALL {
            if !self.permit_out[r.index()] && want[r.index()] {
                hw.set_permit(r, true);
                self.permit_out[r.index()] = true;
            }
        }
        // Keys follow on the next write once the permit is out.
        let w = self.exp_word();
        if self.exp_written != Some(w) && EXPANDER.write_outputs(hw.i2c(), w).is_ok() {
            self.exp_written = Some(w);
        }
        self.check_tx_sense(now);
    }

    /// F14 plausibility (C-3): keyed with the permit for 500 ms without TX sense
    /// flags the port once. TX is not blocked.
    fn check_tx_sense(&mut self, now: Ms) {
        for r in Radio::ALL {
            let i = r.index();
            let keyed = self.permit_out[i] && self.want_key[i];
            if !keyed {
                self.keyed_since[i] = None;
                self.sense_fault[i] = false;
                continue;
            }
            let since = *self.keyed_since[i].get_or_insert(now);
            let sense = self.inputs.is_some_and(|x| x.tx_sense[i]);
            if !sense && !self.sense_fault[i] && now.saturating_sub(since) >= TX_SENSE_PLAUSIBLE {
                self.sense_fault[i] = true;
                self.event(Event::TxSenseFault(r));
            }
        }
        self.check_tx_without_permit(now);
    }

    /// F15 (D-188): TX sense active while the radio has no permit, for longer than
    /// [`TX_NOPERMIT_DEBOUNCE`], outside the [`TX_NOPERMIT_GRACE`] after its permit
    /// went off (the normal RF tail). Reported once per episode; nothing stops by
    /// itself: the operator decides.
    fn check_tx_without_permit(&mut self, now: Ms) {
        for r in Radio::ALL {
            let i = r.index();
            let sense = self.inputs.is_some_and(|x| x.tx_sense[i]);
            if !sense {
                self.nopermit_since[i] = None;
                self.nopermit[i] = false;
                continue;
            }
            let in_tail = now.saturating_sub(self.permit_off_at[i]) < TX_NOPERMIT_GRACE;
            if self.permit_out[i] || in_tail {
                self.nopermit_since[i] = None;
                continue;
            }
            let since = *self.nopermit_since[i].get_or_insert(now);
            if !self.nopermit[i] && now.saturating_sub(since) >= TX_NOPERMIT_DEBOUNCE {
                self.nopermit[i] = true;
                self.event(Event::TxWithoutPermit(r));
            }
        }
    }

    fn drop_all<H: ShackHw>(&mut self, hw: &mut H) {
        for r in Radio::ALL {
            hw.set_permit(r, false);
            self.permit_out[r.index()] = false;
        }
    }

    /// Add a command for the box. A command that is already queued is not added
    /// twice (all commands set a state, link-protocol.md 5).
    fn queue(&mut self, cmd: Command) -> Result<(), Refusal> {
        if self.pending.iter().any(|c| *c == cmd) {
            return Ok(());
        }
        self.pending.push_back(cmd).map_err(|_| Refusal::QueueFull)
    }

    fn event(&mut self, e: Event) {
        if self.events.is_full() {
            self.events.pop_front();
        }
        let _ = self.events.push_back(e);
        self.host_event(e);
    }

    /// True after a supervisor reset during operation, until `clearfault`.
    ///
    /// The firmware cannot read FAULT itself. It knows a fault when the expander
    /// was reset after start-up (the expander RESET is RESET_N, C-2).
    pub fn fault_known(&self) -> bool {
        self.fault_known
    }
}
