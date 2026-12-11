//! Output selector row-click handling (local, MPD, AirPlay, Chromecast).
//!
//! Extracted from `window.rs` — handles switching the active audio output
//! when the user clicks a row in the output selector popover.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;

use adw::prelude::*;
use tracing::{info, warn};

use crate::audio::airplay_output::AirPlayOutput;
use crate::audio::chromecast_output::ChromecastOutput;
use crate::audio::mpd_output::{control_plan, MpdControlMode, MpdOutput};
use crate::audio::output::{AudioOutput, OutputType};
use crate::audio::PlayerEvent;

use super::output_dialogs::load_saved_outputs;
use super::playback::PlaybackSession;

/// Stable identity for a selectable output endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    Local,
    Mpd {
        host: String,
        port: u16,
        exclusive_control: bool,
        /// User opted in to automatic detection of exclusive control before
        /// automatic orphan cleanup. Independent of `exclusive_control`: a
        /// user can confirm exclusive control without opting in to detection
        /// (and vice versa). The default for new saved entries is `false`.
        detection_enabled: bool,
    },
    AirPlay {
        host: String,
        port: u16,
    },
    Chromecast {
        address: SocketAddr,
    },
}

fn output_change_required(active: &OutputTarget, requested: &OutputTarget) -> bool {
    active != requested
}

enum OutputActivation {
    Local,
    Remote(Box<dyn AudioOutput>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputSelectionOutcome {
    Reselected,
    Changed,
    Unavailable,
}

fn external_retirement_after_selection(
    outcome: OutputSelectionOutcome,
    external_source: Option<crate::architecture::SourceId>,
) -> Option<crate::architecture::SourceId> {
    (outcome == OutputSelectionOutcome::Changed)
        .then_some(external_source)
        .flatten()
}

fn output_type_for_target(target: &OutputTarget) -> OutputType {
    match target {
        OutputTarget::Local => OutputType::Local,
        OutputTarget::Mpd { .. } => OutputType::Mpd,
        OutputTarget::AirPlay { .. } => OutputType::AirPlay,
        OutputTarget::Chromecast { .. } => OutputType::Chromecast,
    }
}

/// Keep the header slider authoritative when changing output implementations.
///
/// Remote outputs are constructed from the slider value, but the parked local
/// output retains its previous cached volume. Reapplying the slider after every
/// committed selection prevents restoring Local from silently reviving that
/// stale level. Outputs such as MPD that own their volume remain untouched.
fn reconcile_selected_output_volume(output: &mut dyn AudioOutput, slider_volume: f64) -> bool {
    let supports_volume = output.supports_volume();
    if supports_volume {
        output.set_volume(slider_volume.clamp(0.0, 1.0));
    }
    supports_volume
}

/// Validate a requested endpoint without touching the playback session or
/// invoking either output. The activation stays owned by the caller until the
/// coordinator has retired the predecessor occurrence.
fn preflight_output_selection(
    active_target: &OutputTarget,
    requested: &OutputTarget,
    active_output: &dyn AudioOutput,
    parked_local: &Option<Box<dyn AudioOutput>>,
    activation: &OutputActivation,
) -> OutputSelectionOutcome {
    if !output_change_required(active_target, requested) {
        return OutputSelectionOutcome::Reselected;
    }

    let slots_are_consistent = active_output.output_type() == output_type_for_target(active_target)
        && match active_target {
            OutputTarget::Local => parked_local.is_none(),
            _ => parked_local
                .as_ref()
                .is_some_and(|output| output.output_type() == OutputType::Local),
        };
    if !slots_are_consistent {
        return OutputSelectionOutcome::Unavailable;
    }

    let activation_is_valid = match (requested, activation) {
        (OutputTarget::Local, OutputActivation::Local) => parked_local
            .as_ref()
            .is_some_and(|output| output.output_type() == OutputType::Local),
        (OutputTarget::Local, OutputActivation::Remote(_)) | (_, OutputActivation::Local) => false,
        (target, OutputActivation::Remote(output)) => {
            output.output_type() == output_type_for_target(target)
        }
    };
    if !activation_is_valid {
        return OutputSelectionOutcome::Unavailable;
    }

    OutputSelectionOutcome::Changed
}

/// Stop and replace a previously validated output. The caller must clear the
/// session and retire coordinator ownership before entering this function.
fn commit_preflighted_output_selection(
    active_target: &mut OutputTarget,
    requested: OutputTarget,
    active_output: &mut Box<dyn AudioOutput>,
    parked_local: &mut Option<Box<dyn AudioOutput>>,
    activation: OutputActivation,
) {
    debug_assert_eq!(
        preflight_output_selection(
            active_target,
            &requested,
            active_output.as_ref(),
            parked_local,
            &activation,
        ),
        OutputSelectionOutcome::Changed,
        "a preflighted output transaction remains stable on the GTK thread"
    );

    active_output.stop();

    match activation {
        OutputActivation::Local => {
            let Some(local) = parked_local.take() else {
                unreachable!("local activation was validated above");
            };
            *active_output = local;
        }
        OutputActivation::Remote(remote) => {
            let previous = std::mem::replace(active_output, remote);
            if matches!(active_target, OutputTarget::Local) {
                *parked_local = Some(previous);
            }
        }
    }

    *active_target = requested;
}

/// Apply a selection to directly owned test state. Production uses the shared
/// two-phase helper below so coordinator ingress occurs between session proof
/// revocation and the first output call.
#[cfg(test)]
fn apply_output_selection(
    active_target: &mut OutputTarget,
    requested: OutputTarget,
    session: &mut PlaybackSession,
    active_output: &mut Box<dyn AudioOutput>,
    parked_local: &mut Option<Box<dyn AudioOutput>>,
    activation: OutputActivation,
) -> OutputSelectionOutcome {
    let outcome = preflight_output_selection(
        active_target,
        &requested,
        active_output.as_ref(),
        parked_local,
        &activation,
    );
    if outcome != OutputSelectionOutcome::Changed {
        return outcome;
    }

    session.clear();
    commit_preflighted_output_selection(
        active_target,
        requested,
        active_output,
        parked_local,
        activation,
    );
    OutputSelectionOutcome::Changed
}

/// Preflight the complete output-selection state, clear the session proof,
/// release every guard, then retire process-scoped coordinator ownership
/// before stopping, dropping, or swapping the predecessor output. Failed
/// construction and same-target reselection never run the callback.
fn apply_shared_output_selection(
    active_target: &Rc<RefCell<OutputTarget>>,
    requested: OutputTarget,
    playback_session: &Rc<RefCell<PlaybackSession>>,
    active_output: &Rc<RefCell<Box<dyn AudioOutput>>>,
    parked_local: &Rc<RefCell<Option<Box<dyn AudioOutput>>>>,
    activation: OutputActivation,
    retire_predecessor: impl FnOnce(),
) -> (
    OutputSelectionOutcome,
    Option<crate::architecture::SourceId>,
) {
    let outcome = {
        let target = active_target.borrow();
        let output = active_output.borrow();
        let parked = parked_local.borrow();
        preflight_output_selection(&target, &requested, output.as_ref(), &parked, &activation)
    };
    if outcome != OutputSelectionOutcome::Changed {
        return (outcome, None);
    }

    let external_source = {
        let mut session = playback_session.borrow_mut();
        let external_source = session.current_external_source_id();
        session.clear();
        external_source
    };

    // No target/session/output/parking guard crosses coordinator ingress.
    // The old output remains untouched until the predecessor proof is gone.
    retire_predecessor();

    {
        let mut target = active_target.borrow_mut();
        let mut output = active_output.borrow_mut();
        let mut parked = parked_local.borrow_mut();
        commit_preflighted_output_selection(
            &mut target,
            requested,
            &mut output,
            &mut parked,
            activation,
        );
    }

    (OutputSelectionOutcome::Changed, external_source)
}

/// Whether same-target reselection of this target can ever need the
/// lapsed-supervisor rebuild. Only `Mpd` targets confirmed for exclusive
/// control with detection enabled produce a supervised plan; every other
/// target — and an unsupervised MPD plan — never lapses, so their
/// same-target reselection keeps the non-perturbing no-op path.
fn supervision_rebuild_applies(target: &OutputTarget) -> bool {
    match target {
        OutputTarget::Mpd {
            exclusive_control,
            detection_enabled,
            ..
        } => {
            let plan = control_plan(*exclusive_control, *detection_enabled);
            plan.supervised && plan.mode == MpdControlMode::Exclusive
        }
        OutputTarget::Local | OutputTarget::AirPlay { .. } | OutputTarget::Chromecast { .. } => {
            false
        }
    }
}

/// Commit a same-target rebuild of the active output — the documented
/// recovery for a lapsed supervised MPD supervisor. The requested endpoint
/// equals the active one by definition, so
/// [`apply_shared_output_selection`]'s preflight (which deliberately
/// rejects an unchanged target) cannot be used; this helper validates the
/// activation against the CURRENT target instead and keeps the identical
/// ordering guarantees: the playback-session proof is cleared before
/// coordinator ingress, the predecessor is retired between proof revocation
/// and the first output call, then stopped and replaced. The target itself
/// is unchanged.
fn commit_same_target_output_rebuild(
    active_target: &Rc<RefCell<OutputTarget>>,
    playback_session: &Rc<RefCell<PlaybackSession>>,
    active_output: &Rc<RefCell<Box<dyn AudioOutput>>>,
    activation: OutputActivation,
    retire_predecessor: impl FnOnce(),
) -> (
    OutputSelectionOutcome,
    Option<crate::architecture::SourceId>,
) {
    // Same target: the fresh activation must still typecheck against the
    // CURRENT target, and the slot it replaces must be of the same type —
    // otherwise the rebuild is unavailable and the old (refusing) output
    // stays in place untouched.
    let valid = {
        let target = active_target.borrow();
        let output = active_output.borrow();
        match &activation {
            OutputActivation::Remote(remote) => {
                remote.output_type() == output_type_for_target(&target)
                    && output.output_type() == output_type_for_target(&target)
            }
            OutputActivation::Local => false,
        }
    };
    if !valid {
        return (OutputSelectionOutcome::Unavailable, None);
    }

    // The fresh instance owns no playback session: clear the proof before
    // the replacement so a stale queue cursor can never attach to it.
    let external_source = {
        let mut session = playback_session.borrow_mut();
        let external_source = session.current_external_source_id();
        session.clear();
        external_source
    };

    // No guard crosses coordinator ingress — the old output remains
    // untouched until the predecessor proof is gone.
    retire_predecessor();

    {
        let mut output = active_output.borrow_mut();
        output.stop();
        if let OutputActivation::Remote(remote) = activation {
            *output = remote;
        }
    }

    (OutputSelectionOutcome::Changed, external_source)
}

/// Wire the output selector popover: switching between local, MPD,
/// AirPlay, and Chromecast outputs.
///
/// This function does not use `WindowState` because it operates on audio
/// output state only, not track/sidebar state.
#[allow(clippy::too_many_arguments)]
pub fn setup_output_selector(
    output_list: &gtk::ListBox,
    output_button: &gtk::MenuButton,
    active_output: &Rc<RefCell<Box<dyn AudioOutput>>>,
    parked_local: &Rc<RefCell<Option<Box<dyn AudioOutput>>>>,
    active_target: &Rc<RefCell<OutputTarget>>,
    playback_session: &Rc<RefCell<PlaybackSession>>,
    clear_playback_ui: Rc<dyn Fn()>,
    event_sender: &async_channel::Sender<PlayerEvent>,
    volume_scale: &gtk::Scale,
    rt_handle: &tokio::runtime::Handle,
    source_registry: &crate::source_registry::SourceRegistry,
    lastfm_playback: &crate::lastfm::playback_coordinator::LastFmPlaybackCoordinatorBinding,
    app_config: &Rc<RefCell<super::preferences::AppConfig>>,
) {
    let active_output = active_output.clone();
    let parked_local = parked_local.clone();
    let active_target = active_target.clone();
    let playback_session = playback_session.clone();
    let event_sender = event_sender.clone();
    let volume_scale = volume_scale.clone();
    let output_button = output_button.clone();
    let source_registry = source_registry.clone();
    let lastfm_playback = lastfm_playback.clone();
    let app_config = app_config.clone();
    // Real runtime handle for embedded media servers used by remote outputs.
    let rt_handle = rt_handle.clone();

    output_list.connect_row_activated(move |list_box, activated_row| {
        let idx = activated_row.index();

        let Some(requested_target) = target_for_row(list_box, activated_row) else {
            return;
        };

        // Selecting the already-active endpoint must not stop or otherwise
        // perturb playback — with one documented exception: when the active
        // output is a supervised MPD instance whose supervisor has LAPSED,
        // re-selecting the row is the user's recovery gesture. The fresh
        // construction below is the only path that re-arms the supervisor
        // (construction time IS the explicit reconfirmation), so the
        // reselection must fall through to the rebuild instead of being
        // swallowed as a no-op. A healthy supervisor keeps the
        // non-perturbing behavior, and targets that cannot carry a
        // supervisor never take the rebuild path.
        let same_target = !output_change_required(&active_target.borrow(), &requested_target);
        let rebuild_lapsed_supervision = same_target
            && supervision_rebuild_applies(&requested_target)
            && active_output.borrow().supervision_lapsed();
        if same_target && !rebuild_lapsed_supervision {
            update_checkmarks(list_box, idx);
            if let Some(popover) = output_button.popover() {
                popover.popdown();
            }
            return;
        }
        if rebuild_lapsed_supervision {
            info!(
                ?requested_target,
                "Rebuilding lapsed supervised MPD output on reselection"
            );
        }

        // Output changes deliberately clear rather than implicitly transfer a
        // session. This avoids leaving a queue cursor attached to an output
        // that has no media loaded.
        let previous_output_type = active_output.borrow().output_type();
        info!(
            ?previous_output_type,
            ?requested_target,
            "Changing audio output"
        );

        let row_name = output_row_name(activated_row);
        let activation = match &requested_target {
            OutputTarget::Local => OutputActivation::Local,
            OutputTarget::Chromecast { address } => {
                let output = ChromecastOutput::new(
                    &row_name,
                    *address,
                    event_sender.clone(),
                    volume_scale.value(),
                )
                .with_runtime(rt_handle.clone())
                .with_http_port(app_config.borrow().cast_http_port());
                OutputActivation::Remote(Box::new(output))
            }
            OutputTarget::AirPlay { host, port } => {
                let output = AirPlayOutput::new(
                    &row_name,
                    host,
                    *port,
                    event_sender.clone(),
                    volume_scale.value(),
                )
                .with_runtime(rt_handle.clone());
                OutputActivation::Remote(Box::new(output))
            }
            OutputTarget::Mpd {
                host,
                port,
                exclusive_control,
                detection_enabled,
            } => {
                // Single shared translation of the persisted flags: the
                // user's explicit exclusive confirmation is the only grant;
                // `detection_enabled` only wires the revoke-only supervisor.
                // Fail-closed for every other combination (see
                // [`control_plan`]).
                let plan = control_plan(*exclusive_control, *detection_enabled);
                let output = MpdOutput::new(
                    &row_name,
                    host,
                    *port,
                    plan,
                    event_sender.clone(),
                )
                .with_runtime(rt_handle.clone());
                OutputActivation::Remote(Box::new(output))
            }
        };

        let (outcome, external_source) = if rebuild_lapsed_supervision {
            // Same-target rebuild: apply_shared_output_selection would
            // preflight-reject an unchanged target, so the lapsed instance
            // goes through the dedicated same-target commit with the
            // identical session-proof → coordinator-retire → stop/replace
            // ordering.
            commit_same_target_output_rebuild(
                &active_target,
                &playback_session,
                &active_output,
                activation,
                || {
                    let _ = lastfm_playback.retire(
                        crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::OutputReplacement,
                    );
                },
            )
        } else {
            apply_shared_output_selection(
                &active_target,
                requested_target,
                &playback_session,
                &active_output,
                &parked_local,
                activation,
                || {
                    let _ = lastfm_playback.retire(
                        crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::OutputReplacement,
                    );
                },
            )
        };
        if outcome != OutputSelectionOutcome::Changed {
            warn!(?outcome, "Output selection could not be committed");
            return;
        }

        super::open_files::invalidate_admission();
        if let Some(source_id) = external_retirement_after_selection(outcome, external_source) {
            let _ = source_registry.retire_external(source_id);
        }

        clear_playback_ui();
        let supports_volume = reconcile_selected_output_volume(
            active_output.borrow_mut().as_mut(),
            volume_scale.value(),
        );
        volume_scale.set_sensitive(supports_volume);
        info!(output = %row_name, "Audio output changed");

        // ── Update checkmark visibility on all rows ───────────
        update_checkmarks(list_box, idx);

        // Close the popover after selection.
        if let Some(popover) = output_button.popover() {
            popover.popdown();
        }
    });
}

fn target_for_row(
    list_box: &gtk::ListBox,
    activated_row: &gtk::ListBoxRow,
) -> Option<OutputTarget> {
    let idx = activated_row.index();
    if idx == 0 {
        return Some(OutputTarget::Local);
    }

    let icon = row_icon_name(activated_row);
    let host_port = activated_row.widget_name().to_string();
    if icon == CHROMECAST_ROW_ICON {
        let address = host_port.parse().ok()?;
        return Some(OutputTarget::Chromecast { address });
    }
    if icon == AIRPLAY_ROW_ICON {
        let (host, port) = parse_host_port(airplay_row_endpoint(&host_port), 7000);
        return Some(OutputTarget::AirPlay { host, port });
    }

    let saved = load_saved_outputs();
    let mpd_idx = mpd_index_before_row(list_box, idx);
    saved.get(mpd_idx).map(|entry| OutputTarget::Mpd {
        host: entry.host.clone(),
        port: entry.port,
        exclusive_control: entry.exclusive_control,
        detection_enabled: entry.detection_enabled,
    })
}

/// Icons of discovered receiver rows. The icon is a row's kind
/// discriminator: AirPlay and Chromecast rows both store an endpoint.
pub(super) const AIRPLAY_ROW_ICON: &str = "network-wireless-symbolic";
pub(super) const CHROMECAST_ROW_ICON: &str = "video-display-symbolic";

/// Separates a discovered AirPlay row's `host:port` endpoint from its device
/// identifier in the row widget name.
const AIRPLAY_ROW_ID_SEPARATOR: char = '|';

/// Widget name of a discovered AirPlay row: `host:port`, plus `|<device id>`
/// when discovery retained one. Rows are keyed by this identity rather than by
/// display name, so receivers that share a name stay separately selectable.
pub(super) fn encode_airplay_row_identity(endpoint: &str, device_id: Option<&str>) -> String {
    match device_id {
        Some(id) if !id.is_empty() => format!("{endpoint}{AIRPLAY_ROW_ID_SEPARATOR}{id}"),
        _ => endpoint.to_string(),
    }
}

/// The `host:port` endpoint of an AirPlay row identity, without any device
/// identifier.
pub(super) fn airplay_row_endpoint(identity: &str) -> &str {
    identity
        .split_once(AIRPLAY_ROW_ID_SEPARATOR)
        .map_or(identity, |(endpoint, _)| endpoint)
}

pub(super) fn row_icon_name(row: &gtk::ListBoxRow) -> gtk::glib::GString {
    row.first_child()
        .and_then(|inner| inner.downcast::<gtk::Box>().ok())
        .and_then(|row_box| {
            row_box
                .first_child()
                .and_then(|image| image.downcast::<gtk::Image>().ok())
        })
        .and_then(|icon| icon.icon_name())
        .unwrap_or_default()
}

fn output_row_name(row: &gtk::ListBoxRow) -> String {
    row.first_child()
        .and_then(|inner| inner.downcast::<gtk::Box>().ok())
        .and_then(|row_box| {
            row_box
                .first_child()
                .and_then(|icon| icon.next_sibling())
                .and_then(|l| l.downcast::<gtk::Label>().ok())
        })
        .map(|l| l.text().to_string())
        .unwrap_or_default()
}

/// Count MPD rows before `idx`, excluding local and discovered receiver rows.
fn mpd_index_before_row(list_box: &gtk::ListBox, idx: i32) -> usize {
    let mut mpd_idx = 0usize;
    let mut child = list_box.first_child();
    let mut row_count = 0i32;
    while let Some(c) = child {
        if row_count > 0 && row_count < idx {
            // Check if this row is an MPD row.
            let is_mpd = c
                .first_child()
                .and_then(|inner| inner.downcast::<gtk::Box>().ok())
                .and_then(|rb| {
                    rb.first_child()
                        .and_then(|i| i.downcast::<gtk::Image>().ok())
                })
                .and_then(|icon| icon.icon_name())
                .is_some_and(|n| n == "network-server-symbolic");
            if is_mpd {
                mpd_idx += 1;
            }
        }
        row_count += 1;
        child = c.next_sibling();
    }
    mpd_idx
}

/// Parse "host:port" from a widget name string, with a default port fallback.
fn parse_host_port(host_port: &str, default_port: u16) -> (String, u16) {
    if let Some(colon) = host_port.rfind(':') {
        let h = &host_port[..colon];
        let p = host_port[colon + 1..]
            .parse::<u16>()
            .unwrap_or(default_port);
        (h.to_string(), p)
    } else {
        (host_port.to_string(), default_port)
    }
}

/// Update checkmark visibility on all output selector rows.
fn update_checkmarks(list_box: &gtk::ListBox, active_idx: i32) {
    let mut row_idx = 0i32;
    let mut child = list_box.first_child();
    while let Some(c) = child {
        // Each row is a gtk::ListBoxRow wrapping our gtk::Box.
        if let Some(row_box) = c
            .first_child()
            .and_then(|inner| inner.downcast::<gtk::Box>().ok())
        {
            // The checkmark is the last child Image with widget name "output-check".
            let mut box_child = row_box.first_child();
            while let Some(bc) = box_child {
                if let Some(img) = bc.downcast_ref::<gtk::Image>() {
                    if img.widget_name() == "output-check" {
                        img.set_visible(row_idx == active_idx);
                    }
                }
                box_child = bc.next_sibling();
            }
        }
        row_idx += 1;
        child = c.next_sibling();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::audio::PlayerEventGeneration;
    use crate::ui::header_bar::RepeatMode;

    #[test]
    fn airplay_row_identity_round_trips_to_the_endpoint() {
        let identity = encode_airplay_row_identity("10.0.0.5:7000", Some("AABBCCDDEEFF"));
        assert_eq!(identity, "10.0.0.5:7000|AABBCCDDEEFF");
        assert_eq!(
            parse_host_port(airplay_row_endpoint(&identity), 7000),
            ("10.0.0.5".to_string(), 7000)
        );

        for bare in [
            encode_airplay_row_identity("den.local:5000", None),
            encode_airplay_row_identity("den.local:5000", Some("")),
        ] {
            assert_eq!(bare, "den.local:5000");
            assert_eq!(airplay_row_endpoint(&bare), "den.local:5000");
        }
    }

    #[derive(Debug, Default)]
    struct FakeOutputState {
        generations: Vec<PlayerEventGeneration>,
        loads: Vec<String>,
        stops: usize,
        drops: usize,
    }

    struct FakeOutput {
        name: String,
        output_type: OutputType,
        state: Rc<RefCell<FakeOutputState>>,
        order: Option<Rc<RefCell<Vec<&'static str>>>>,
        reject_loads: Cell<usize>,
        lapsed: Cell<bool>,
        volume: f64,
    }

    impl FakeOutput {
        fn boxed(
            name: &str,
            output_type: OutputType,
            reject_loads: usize,
        ) -> (Box<dyn AudioOutput>, Rc<RefCell<FakeOutputState>>) {
            Self::boxed_with_order(name, output_type, reject_loads, None)
        }

        fn boxed_with_order(
            name: &str,
            output_type: OutputType,
            reject_loads: usize,
            order: Option<Rc<RefCell<Vec<&'static str>>>>,
        ) -> (Box<dyn AudioOutput>, Rc<RefCell<FakeOutputState>>) {
            Self::build(name, output_type, reject_loads, order, false)
        }

        /// A supervised MPD fake whose supervisor has lapsed.
        fn boxed_lapsed_with_order(
            name: &str,
            output_type: OutputType,
            reject_loads: usize,
            order: Option<Rc<RefCell<Vec<&'static str>>>>,
        ) -> (Box<dyn AudioOutput>, Rc<RefCell<FakeOutputState>>) {
            Self::build(name, output_type, reject_loads, order, true)
        }

        fn build(
            name: &str,
            output_type: OutputType,
            reject_loads: usize,
            order: Option<Rc<RefCell<Vec<&'static str>>>>,
            lapsed: bool,
        ) -> (Box<dyn AudioOutput>, Rc<RefCell<FakeOutputState>>) {
            let state = Rc::new(RefCell::new(FakeOutputState::default()));
            (
                Box::new(Self {
                    name: name.to_string(),
                    output_type,
                    state: Rc::clone(&state),
                    order,
                    reject_loads: Cell::new(reject_loads),
                    lapsed: Cell::new(lapsed),
                    volume: 0.5,
                }),
                state,
            )
        }
    }

    impl Drop for FakeOutput {
        fn drop(&mut self) {
            if let Some(order) = &self.order {
                order.borrow_mut().push("output-drop");
            }
            self.state.borrow_mut().drops += 1;
        }
    }

    impl AudioOutput for FakeOutput {
        fn name(&self) -> &str {
            &self.name
        }

        fn output_type(&self) -> OutputType {
            self.output_type
        }

        fn supervision_lapsed(&self) -> bool {
            self.lapsed.get()
        }

        fn supports_volume(&self) -> bool {
            self.output_type != OutputType::Mpd
        }

        fn load_uri(&self, uri: &str) -> bool {
            self.state.borrow_mut().loads.push(uri.to_string());
            let remaining = self.reject_loads.get();
            if remaining == 0 {
                true
            } else {
                self.reject_loads.set(remaining - 1);
                false
            }
        }

        fn load_resolved(&self, _request: crate::architecture::media::ResolvedHttpRequest) -> bool {
            false
        }

        fn load_local(&self, _media: crate::local::resolver::ResolvedLocalMedia) -> bool {
            false
        }

        fn set_event_generation(&self, generation: PlayerEventGeneration) {
            self.state.borrow_mut().generations.push(generation);
        }

        fn play(&self) {}

        fn pause(&self) {}

        fn stop(&self) {
            if let Some(order) = &self.order {
                order.borrow_mut().push("output-stop");
            }
            self.state.borrow_mut().stops += 1;
        }

        fn toggle_play_pause(&self) {}

        fn seek_to(&self, _position_ms: u64) {}

        fn set_volume(&mut self, level: f64) {
            self.volume = level;
        }

        fn volume(&self) -> f64 {
            self.volume
        }

        fn state(&self) -> crate::audio::PlayerState {
            crate::audio::PlayerState::Stopped
        }

        fn position_ms(&self) -> Option<u64> {
            None
        }
    }

    #[test]
    fn reselecting_current_output_is_a_no_op() {
        let current = OutputTarget::Local;
        assert!(!output_change_required(&current, &OutputTarget::Local));

        let current = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: false,
        };
        assert!(!output_change_required(&current, &current));
    }

    #[test]
    fn approving_the_same_mpd_endpoint_is_a_real_output_change() {
        let unconfirmed = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: false,
            detection_enabled: false,
        };
        let exclusive = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: false,
        };
        assert!(output_change_required(&unconfirmed, &exclusive));
    }

    #[test]
    fn enabling_detection_for_the_same_mpd_endpoint_is_a_real_output_change() {
        let confirmed = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: false,
        };
        let detected = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: true,
        };
        assert!(output_change_required(&confirmed, &detected));
    }

    #[test]
    fn endpoint_identity_distinguishes_real_output_changes() {
        let first = OutputTarget::Chromecast {
            address: "192.0.2.10:8009".parse().unwrap(),
        };
        let second = OutputTarget::Chromecast {
            address: "192.0.2.11:8009".parse().unwrap(),
        };
        assert!(output_change_required(&first, &second));
        assert!(output_change_required(&first, &OutputTarget::Local));
    }

    #[test]
    fn committed_output_changes_keep_the_slider_volume_across_local_restore() {
        let (mut active_output, _) = FakeOutput::boxed("local", OutputType::Local, 0);
        active_output.set_volume(0.2);
        let mut parked_local = None;
        let mut active_target = OutputTarget::Local;
        let mut session = PlaybackSession::default();

        let (cast, _) = FakeOutput::boxed("cast", OutputType::Chromecast, 0);
        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Chromecast {
                    address: "192.0.2.10:8009".parse().unwrap(),
                },
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Remote(cast),
            ),
            OutputSelectionOutcome::Changed
        );
        assert!(reconcile_selected_output_volume(
            active_output.as_mut(),
            0.8
        ));
        assert_eq!(active_output.volume().to_bits(), 0.8_f64.to_bits());

        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Local,
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Local,
            ),
            OutputSelectionOutcome::Changed
        );
        assert_eq!(
            active_output.volume().to_bits(),
            0.2_f64.to_bits(),
            "the parked output still has its old cached level before reconciliation"
        );
        assert!(reconcile_selected_output_volume(
            active_output.as_mut(),
            0.8
        ));
        assert_eq!(active_output.volume().to_bits(), 0.8_f64.to_bits());
    }

    #[test]
    fn selected_outputs_without_volume_control_are_not_mutated() {
        let (mut mpd, _) = FakeOutput::boxed("mpd", OutputType::Mpd, 0);
        let original = mpd.volume();

        assert!(!reconcile_selected_output_volume(mpd.as_mut(), 0.8));
        assert_eq!(mpd.volume().to_bits(), original.to_bits());
    }

    #[test]
    fn external_retirement_requires_a_committed_real_output_change() {
        let source_id = crate::architecture::SourceId::external();
        assert_eq!(
            external_retirement_after_selection(OutputSelectionOutcome::Changed, Some(source_id)),
            Some(source_id)
        );
        assert_eq!(
            external_retirement_after_selection(
                OutputSelectionOutcome::Reselected,
                Some(source_id)
            ),
            None
        );
        assert_eq!(
            external_retirement_after_selection(
                OutputSelectionOutcome::Unavailable,
                Some(source_id)
            ),
            None
        );
    }

    #[test]
    fn supervision_rebuild_only_applies_to_supervised_exclusive_mpd_targets() {
        let confirmed_detected = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: true,
        };
        assert!(supervision_rebuild_applies(&confirmed_detected));

        // Confirmed but unsupervised: the user's confirmation alone governs,
        // nothing can lapse, so same-target reselection stays a no-op.
        let confirmed_undetected = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: false,
        };
        assert!(!supervision_rebuild_applies(&confirmed_undetected));

        // Detection without confirmation is fail-closed: no supervisor.
        let unconfirmed = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: false,
            detection_enabled: true,
        };
        assert!(!supervision_rebuild_applies(&unconfirmed));
        assert!(!supervision_rebuild_applies(&OutputTarget::Local));
        assert!(!supervision_rebuild_applies(&OutputTarget::AirPlay {
            host: "music.local".to_string(),
            port: 7000,
        }));
        assert!(!supervision_rebuild_applies(&OutputTarget::Chromecast {
            address: "192.168.0.20:8009".parse().unwrap(),
        }));
    }

    /// Shared fixtures for a same-target supervised MPD rebuild: the active
    /// slot holds a lapsed supervised output, the target is a supervised
    /// exclusive MPD endpoint, and the playback session still holds an owned
    /// queue item — exactly the state in which a rebuild must revoke the
    /// session proof before touching the predecessor.
    struct LapsedSupervisedRebuildFixture {
        order: Rc<RefCell<Vec<&'static str>>>,
        lapsed_state: Rc<RefCell<FakeOutputState>>,
        active_output: Rc<RefCell<Box<dyn AudioOutput>>>,
        active_target: Rc<RefCell<OutputTarget>>,
        playback_session: Rc<RefCell<PlaybackSession>>,
    }

    fn lapsed_supervised_mpd_fixture() -> LapsedSupervisedRebuildFixture {
        let order = Rc::new(RefCell::new(Vec::new()));
        let (lapsed, lapsed_state) = FakeOutput::boxed_lapsed_with_order(
            "mpd-lapsed",
            OutputType::Mpd,
            0,
            Some(order.clone()),
        );
        let active_output = Rc::new(RefCell::new(lapsed));
        let active_target = Rc::new(RefCell::new(OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: true,
        }));
        let playback_session = Rc::new(RefCell::new(PlaybackSession::default()));
        assert!(playback_session.borrow_mut().replace_queue(
            vec![super::super::playback::QueueItem::direct_for_test(
                "file:///tmp/owned.flac".to_string(),
                "Owned".to_string(),
                "Artist".to_string(),
                "Album".to_string(),
            )],
            0,
        ));
        LapsedSupervisedRebuildFixture {
            order,
            lapsed_state,
            active_output,
            active_target,
            playback_session,
        }
    }

    #[test]
    fn same_target_rebuild_clears_the_session_then_stops_and_replaces_the_lapsed_output() {
        let fx = lapsed_supervised_mpd_fixture();
        assert!(fx.playback_session.borrow().has_current());
        let (fresh, _) = FakeOutput::boxed("mpd-fresh", OutputType::Mpd, 0);
        let callbacks = Cell::new(0);

        let (outcome, external_source) = commit_same_target_output_rebuild(
            &fx.active_target,
            &fx.playback_session,
            &fx.active_output,
            OutputActivation::Remote(fresh),
            || {
                fx.order.borrow_mut().push("coordinator-retire");
                assert!(fx.playback_session.try_borrow_mut().is_ok());
                assert!(fx.active_output.try_borrow_mut().is_ok());
                assert!(!fx.playback_session.borrow().has_current());
                callbacks.set(callbacks.get() + 1);
            },
        );
        assert_eq!(outcome, OutputSelectionOutcome::Changed);
        assert_eq!(external_source, None);
        assert_eq!(callbacks.get(), 1);
        // The stale (lapsed) instance is stopped and dropped; the fresh one
        // takes the slot; the target is unchanged by definition.
        assert_eq!(fx.lapsed_state.borrow().stops, 1);
        assert_eq!(
            *fx.order.borrow(),
            ["coordinator-retire", "output-stop", "output-drop"]
        );
        assert_eq!(fx.active_output.borrow().name(), "mpd-fresh");
        assert!(matches!(
            *fx.active_target.borrow(),
            OutputTarget::Mpd { .. }
        ));
    }

    #[test]
    fn same_target_rebuild_is_unavailable_on_activation_type_mismatch() {
        let (local_active, local_state) = FakeOutput::boxed("local", OutputType::Local, 0);
        let (remote_activation, _) = FakeOutput::boxed("mpd", OutputType::Mpd, 0);
        let active_output = Rc::new(RefCell::new(local_active));
        let active_target = Rc::new(RefCell::new(OutputTarget::Local));
        let playback_session = Rc::new(RefCell::new(PlaybackSession::default()));
        assert!(playback_session.borrow_mut().replace_queue(
            vec![super::super::playback::QueueItem::direct_for_test(
                "file:///tmp/owned.flac".to_string(),
                "Owned".to_string(),
                "Artist".to_string(),
                "Album".to_string(),
            )],
            0,
        ));

        let (outcome, external_source) = commit_same_target_output_rebuild(
            &active_target,
            &playback_session,
            &active_output,
            OutputActivation::Remote(remote_activation),
            || {
                panic!("coordinator ingress must stay silent on an invalid rebuild");
            },
        );
        assert_eq!(outcome, OutputSelectionOutcome::Unavailable);
        assert_eq!(external_source, None);
        // The active output is untouched: not stopped, not replaced, and the
        // session proof survives.
        assert_eq!(local_state.borrow().stops, 0);
        assert!(playback_session.borrow().has_current());
        assert_eq!(active_output.borrow().name(), "local");
    }

    #[test]
    fn coordinator_ingress_runs_only_after_committed_change_releases_all_borrows() {
        let order = Rc::new(RefCell::new(Vec::new()));
        let (local, local_state) =
            FakeOutput::boxed_with_order("local", OutputType::Local, 0, Some(order.clone()));
        let (remote, _) = FakeOutput::boxed("mpd", OutputType::Mpd, 0);
        let active_output = Rc::new(RefCell::new(local));
        let parked_local = Rc::new(RefCell::new(None));
        let active_target = Rc::new(RefCell::new(OutputTarget::Local));
        let playback_session = Rc::new(RefCell::new(PlaybackSession::default()));
        assert!(playback_session.borrow_mut().replace_queue(
            vec![super::super::playback::QueueItem::direct_for_test(
                "file:///tmp/owned.flac".to_string(),
                "Owned".to_string(),
                "Artist".to_string(),
                "Album".to_string(),
            )],
            0,
        ));
        assert!(playback_session.borrow().has_current());
        let callbacks = Cell::new(0);

        let (outcome, external_source) = apply_shared_output_selection(
            &active_target,
            OutputTarget::Mpd {
                host: "music.local".to_string(),
                port: 6600,
                exclusive_control: true,
                detection_enabled: false,
            },
            &playback_session,
            &active_output,
            &parked_local,
            OutputActivation::Remote(remote),
            || {
                order.borrow_mut().push("coordinator-retire");
                assert!(active_target.try_borrow_mut().is_ok());
                assert!(playback_session.try_borrow_mut().is_ok());
                assert!(active_output.try_borrow_mut().is_ok());
                assert!(parked_local.try_borrow_mut().is_ok());
                assert!(!playback_session.borrow().has_current());
                assert_eq!(*active_target.borrow(), OutputTarget::Local);
                assert_eq!(active_output.borrow().name(), "local");
                assert_eq!(local_state.borrow().stops, 0);
                callbacks.set(callbacks.get() + 1);
            },
        );
        assert_eq!(outcome, OutputSelectionOutcome::Changed);
        assert_eq!(external_source, None);
        assert_eq!(callbacks.get(), 1);
        assert_eq!(local_state.borrow().stops, 1);
        assert_eq!(*order.borrow(), ["coordinator-retire", "output-stop"]);
        assert!(matches!(*active_target.borrow(), OutputTarget::Mpd { .. }));
        assert_eq!(active_output.borrow().name(), "mpd");
        assert_eq!(parked_local.borrow().as_ref().unwrap().name(), "local");

        let reselected = active_target.borrow().clone();
        let (outcome, _) = apply_shared_output_selection(
            &active_target,
            reselected,
            &playback_session,
            &active_output,
            &parked_local,
            // Identity rejection occurs before this mismatched activation is
            // inspected, and coordinator ingress must remain silent.
            OutputActivation::Local,
            || callbacks.set(callbacks.get() + 1),
        );
        assert_eq!(outcome, OutputSelectionOutcome::Reselected);
        assert_eq!(callbacks.get(), 1);

        assert!(playback_session.borrow_mut().replace_queue(
            vec![super::super::playback::QueueItem::direct_for_test(
                "https://radio.invalid/live".to_string(),
                "Retry".to_string(),
                "Remote".to_string(),
                "Live".to_string(),
            )],
            0,
        ));
        let preserved_identity = playback_session.borrow().current_identity().cloned();
        let (wrong, _) = FakeOutput::boxed("wrong", OutputType::AirPlay, 0);
        let (outcome, _) = apply_shared_output_selection(
            &active_target,
            OutputTarget::Chromecast {
                address: "192.0.2.10:8009".parse().unwrap(),
            },
            &playback_session,
            &active_output,
            &parked_local,
            OutputActivation::Remote(wrong),
            || callbacks.set(callbacks.get() + 1),
        );
        assert_eq!(outcome, OutputSelectionOutcome::Unavailable);
        assert_eq!(callbacks.get(), 1);
        assert_eq!(
            playback_session.borrow().current_identity(),
            preserved_identity.as_ref()
        );
    }

    #[test]
    fn output_slots_preserve_reselect_retry_generation_and_local_restore_semantics() {
        let (mut active_output, local_state) = FakeOutput::boxed("local", OutputType::Local, 0);
        let mut parked_local = None;
        let mut active_target = OutputTarget::Local;
        let queue_item = |name: &str| {
            super::super::playback::QueueItem::direct_for_test(
                format!("file:///tmp/{name}.flac"),
                name.to_string(),
                "Artist".to_string(),
                "Album".to_string(),
            )
        };
        let mut session = PlaybackSession::default();
        assert!(session.replace_queue(
            vec![
                queue_item("first"),
                queue_item("second"),
                queue_item("third")
            ],
            0,
        ));
        assert!(session.advance_for_test(RepeatMode::Off, true).is_some());
        let prior_shuffle_identity = session.current_identity().cloned();
        assert!(session.advance_for_test(RepeatMode::Off, true).is_some());
        let local_load = session
            .load_current_direct(active_output.as_ref())
            .expect("local queue item reaches the active output");
        assert!(local_load.accepted);
        let local_event = PlayerEvent::ended(local_load.generation);
        let local_identity = session.current_identity().cloned();

        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Local,
                &mut session,
                &mut active_output,
                &mut parked_local,
                // The early identity gate must not inspect or consume an
                // activation for the already-active endpoint.
                OutputActivation::Local,
            ),
            OutputSelectionOutcome::Reselected
        );
        assert_eq!(session.current_identity(), local_identity.as_ref());
        assert!(session.accepts_event_generation(local_event.generation()));
        assert_eq!(local_state.borrow().stops, 0);
        assert!(parked_local.is_none());
        assert!(session.previous_for_test(RepeatMode::All, true).is_some());
        assert_eq!(
            session.current_identity(),
            prior_shuffle_identity.as_ref(),
            "same-output reselection preserves shuffle history"
        );
        assert!(session.advance_for_test(RepeatMode::Off, true).is_some());
        assert_eq!(session.current_identity(), local_identity.as_ref());

        let remote_target = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: false,
        };
        let (remote, remote_state) = FakeOutput::boxed("mpd", OutputType::Mpd, 1);
        assert_eq!(
            apply_output_selection(
                &mut active_target,
                remote_target.clone(),
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Remote(remote),
            ),
            OutputSelectionOutcome::Changed
        );
        assert_eq!(active_target, remote_target);
        assert_eq!(active_output.name(), "mpd");
        assert_eq!(local_state.borrow().stops, 1);
        assert!(parked_local.is_some());
        assert!(!session.has_current());
        assert!(!session.accepts_event_generation(local_event.generation()));

        let remote_item = super::super::playback::QueueItem::direct_for_test(
            "https://radio.invalid/live".to_string(),
            "Station".to_string(),
            "Remote".to_string(),
            "Live".to_string(),
        );
        assert!(session.replace_queue(vec![remote_item], 0));
        let rejected = session
            .load_current_direct(active_output.as_ref())
            .expect("remote output receives the current item");
        assert!(!rejected.accepted);
        assert!(session.accepts_event_generation(rejected.generation));

        let retry = session
            .load_current_direct(active_output.as_ref())
            .expect("retry keeps the same queue item");
        assert!(retry.accepted);
        assert_ne!(retry.generation, rejected.generation);
        assert!(!session.accepts_event_generation(rejected.generation));
        assert!(session.accepts_event_generation(retry.generation));
        assert_eq!(
            remote_state.borrow().loads,
            ["https://radio.invalid/live", "https://radio.invalid/live"]
        );

        let cast_target = OutputTarget::Chromecast {
            address: "192.0.2.10:8009".parse().unwrap(),
        };
        let (cast, cast_state) = FakeOutput::boxed("cast", OutputType::Chromecast, 0);
        assert_eq!(
            apply_output_selection(
                &mut active_target,
                cast_target.clone(),
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Remote(cast),
            ),
            OutputSelectionOutcome::Changed
        );
        assert_eq!(active_target, cast_target);
        assert_eq!(active_output.name(), "cast");
        assert!(parked_local.is_some());
        assert_eq!(remote_state.borrow().stops, 1);
        assert_eq!(remote_state.borrow().drops, 1);
        assert!(!session.has_current());
        assert!(!session.accepts_event_generation(retry.generation));

        let cast_item = super::super::playback::QueueItem::direct_for_test(
            "file:///tmp/cast.flac".to_string(),
            "Cast".to_string(),
            "Artist".to_string(),
            "Album".to_string(),
        );
        assert!(session.replace_queue(vec![cast_item], 0));
        let cast_load = session
            .load_current_direct(active_output.as_ref())
            .expect("replacement output receives a fresh queue item");
        assert!(cast_load.accepted);

        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Local,
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Local,
            ),
            OutputSelectionOutcome::Changed
        );
        assert_eq!(active_target, OutputTarget::Local);
        assert_eq!(active_output.name(), "local");
        assert!(parked_local.is_none());
        assert_eq!(cast_state.borrow().stops, 1);
        assert_eq!(cast_state.borrow().drops, 1);
        assert!(!session.has_current());
        assert!(!session.accepts_event_generation(cast_load.generation));

        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Local,
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Local,
            ),
            OutputSelectionOutcome::Reselected
        );
        assert_eq!(local_state.borrow().stops, 1);
    }

    #[test]
    fn an_invalid_replacement_preserves_the_current_output_and_session() {
        let (mut active_output, local_state) = FakeOutput::boxed("local", OutputType::Local, 0);
        let mut parked_local = None;
        let mut active_target = OutputTarget::Local;
        let mut session = PlaybackSession::default();
        assert!(session.replace_queue(
            vec![super::super::playback::QueueItem::direct_for_test(
                "file:///tmp/example.flac".to_string(),
                "Example".to_string(),
                "Artist".to_string(),
                "Album".to_string(),
            )],
            0,
        ));
        let current = session.current_identity().cloned();
        let (wrong_type, wrong_state) = FakeOutput::boxed("wrong", OutputType::AirPlay, 0);

        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Mpd {
                    host: "music.local".to_string(),
                    port: 6600,
                    exclusive_control: true,
                    detection_enabled: false,
                },
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Remote(wrong_type),
            ),
            OutputSelectionOutcome::Unavailable
        );
        assert_eq!(active_target, OutputTarget::Local);
        assert_eq!(active_output.name(), "local");
        assert_eq!(session.current_identity(), current.as_ref());
        assert!(parked_local.is_none());
        assert_eq!(local_state.borrow().stops, 0);
        assert_eq!(wrong_state.borrow().drops, 1);

        let remote_target = OutputTarget::Mpd {
            host: "music.local".to_string(),
            port: 6600,
            exclusive_control: true,
            detection_enabled: false,
        };
        let (mut active_output, remote_state) = FakeOutput::boxed("mpd", OutputType::Mpd, 0);
        let (wrong_parked, wrong_parked_state) =
            FakeOutput::boxed("wrong parked", OutputType::AirPlay, 0);
        let mut parked_local = Some(wrong_parked);
        let mut active_target = remote_target.clone();
        let mut session = PlaybackSession::default();
        assert!(session.replace_queue(
            vec![super::super::playback::QueueItem::direct_for_test(
                "https://radio.invalid/live".to_string(),
                "Station".to_string(),
                "Remote".to_string(),
                "Live".to_string(),
            )],
            0,
        ));
        let load = session
            .load_current_direct(active_output.as_ref())
            .expect("remote queue item reaches the active output");
        let current = session.current_identity().cloned();

        assert_eq!(
            apply_output_selection(
                &mut active_target,
                OutputTarget::Local,
                &mut session,
                &mut active_output,
                &mut parked_local,
                OutputActivation::Local,
            ),
            OutputSelectionOutcome::Unavailable
        );
        assert_eq!(active_target, remote_target);
        assert_eq!(active_output.name(), "mpd");
        assert_eq!(session.current_identity(), current.as_ref());
        assert!(session.accepts_event_generation(load.generation));
        assert_eq!(remote_state.borrow().stops, 0);
        assert_eq!(parked_local.as_ref().unwrap().name(), "wrong parked");
        assert_eq!(wrong_parked_state.borrow().drops, 0);
    }
}
