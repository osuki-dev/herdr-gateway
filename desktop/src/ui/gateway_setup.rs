//! The native first-run Gateway installer. Download totals come from the installer.
use crate::platform::gateway_bootstrap::{self, Remedy, Status};
use rune::El;
use rune_kit::{Button, ButtonVariant, Kit};

use super::{
    copy::tr_ref,
    download_panel::{DownloadPanel, DownloadProgress},
    UiState,
};

pub(super) fn required(status: Status) -> Option<Status> {
    match status {
        Status::Unavailable | Status::Existing | Status::Ready => None,
        other => Some(other),
    }
}

impl UiState {
    pub(super) fn show_gateway_setup(&mut self, status: Status) {
        self.gateway_setup = Some(status);
    }
    pub(super) fn receive_gateway_setup(&mut self, status: Status) {
        // "Still missing" is said every few seconds: it never displaces an
        // install or a start in progress, or its outcome.
        if matches!(status, Status::Missing(_))
            && self
                .gateway_setup
                .as_ref()
                .is_some_and(|shown| !matches!(shown, Status::Missing(_)))
        {
            return;
        }
        self.gateway_setup = if status == Status::Ready && self.gateway_setup.is_some() {
            Some(Status::Ready)
        } else {
            required(status)
        };
    }
    fn start_gateway_setup(&mut self) {
        if matches!(
            self.gateway_setup,
            Some(
                Status::NeedsConsent
                    | Status::Failed
                    | Status::Interrupted
                    | Status::Missing(Remedy::Install)
            )
        ) {
            self.gateway_setup = Some(Status::Installing);
            gateway_bootstrap::retry();
        }
    }
    fn start_installed_gateway(&mut self) {
        if matches!(
            self.gateway_setup,
            Some(Status::Missing(Remedy::Start) | Status::StartFailed)
        ) {
            self.gateway_setup = Some(Status::Starting);
            gateway_bootstrap::start_installed();
        }
    }
    /// A terminal found no Gateway: show what to do about it.
    pub(super) fn offer_gateway_setup(&mut self) {
        gateway_bootstrap::check_again();
    }
    fn finish_gateway_setup(&mut self) {
        if self.gateway_setup == Some(Status::Ready) {
            self.gateway_setup = None;
        }
    }
}

pub(super) fn mount(s: &UiState, k: &Kit, layer: &mut Vec<El>) {
    let Some(status) = s.gateway_setup.as_ref() else {
        return;
    };
    let lang = s.cfg.general.language;
    let tr = |key| tr_ref(lang, key);
    let title = tr(match status {
        Status::NeedsConsent | Status::Checking => "Set up Muqun Gateway",
        Status::Missing(_) => "Muqun Gateway is required",
        Status::StartFailed => "Muqun Gateway did not start",
        Status::Starting => "Starting Muqun Gateway",
        Status::Ready => "Gateway is ready",
        Status::Failed | Status::Interrupted => "Gateway setup needs attention",
        _ => "Installing Muqun Gateway",
    });
    let body = tr(match status {
        Status::NeedsConsent => "Desktop needs Gateway on this computer to open your workspace.",
        Status::Ready => "This computer is ready to pair.",
        _ => status.message(),
    });
    let secondary = match status {
        Status::Ready => None,
        // Installed elsewhere by hand: look again now rather than wait.
        Status::Missing(Remedy::Instructions) => Some(
            Button::new(tr("Check again"))
                .variant(ButtonVariant::Ghost)
                .on_press(|_: &mut UiState| gateway_bootstrap::check_again())
                .build(k)
                .key("gateway-check"),
        ),
        _ => Some(
            Button::new(tr("Quit Muqun"))
                .variant(ButtonVariant::Ghost)
                .on_press_tx(|_: &mut UiState, tx| tx.quit())
                .build(k)
                .key("gateway-quit"),
        ),
    };
    let primary = match status {
        Status::NeedsConsent | Status::Failed | Status::Interrupted => Some(
            Button::new(tr(if *status == Status::NeedsConsent {
                "Download & install"
            } else {
                "Retry"
            }))
            .variant(ButtonVariant::Submit)
            .on_press(UiState::start_gateway_setup)
            .build(k)
            .key("gateway-install"),
        ),
        Status::Missing(Remedy::Install) => Some(
            Button::new(tr("Install Muqun Gateway"))
                .variant(ButtonVariant::Submit)
                .on_press(UiState::start_gateway_setup)
                .build(k)
                .key("gateway-install"),
        ),
        Status::Missing(Remedy::Start) | Status::StartFailed => Some(
            Button::new(tr(if *status == Status::StartFailed {
                "Retry"
            } else {
                "Start Muqun Gateway"
            }))
            .variant(ButtonVariant::Submit)
            .on_press(UiState::start_installed_gateway)
            .build(k)
            .key("gateway-start"),
        ),
        Status::Missing(Remedy::Instructions) => Some(
            Button::new(tr("Open install instructions"))
                .variant(ButtonVariant::Submit)
                .on_press(|_: &mut UiState| {
                    crate::platform::shell::open_url(gateway_bootstrap::INSTRUCTIONS_URL)
                })
                .build(k)
                .key("gateway-instructions"),
        ),
        Status::Ready => Some(
            Button::new(tr("Done"))
                .variant(ButtonVariant::Submit)
                .on_press(UiState::finish_gateway_setup)
                .build(k)
                .key("gateway-done"),
        ),
        _ => None,
    };
    let progress = match *status {
        Status::Downloading { received, total } => {
            Some(DownloadProgress::Bytes { received, total })
        }
        Status::Checking
        | Status::Installing
        | Status::Activating
        | Status::Starting
        | Status::Missing(Remedy::Instructions) => Some(DownloadProgress::Busy),
        Status::Verifying => Some(DownloadProgress::Verifying),
        Status::Ready => Some(DownloadProgress::Complete),
        _ => None,
    };
    let panel = DownloadPanel {
        title,
        message: body,
        progress,
        secondary,
        primary,
    };
    if *status == Status::Ready {
        panel.mount(s, k, layer, UiState::finish_gateway_setup);
    } else {
        panel.mount_required(s, k, layer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_keeps_the_gate_through_failure_and_retry_until_ready() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let mut layer = Vec::new();
            mount(s, &Kit::neutral(true), &mut layer);
            rune_kit::root(rune::el(), layer)
        }
        let (commands, _) = crate::model::commands::channel();
        let mut state = UiState::new(commands);
        state.receive_gateway_setup(Status::Checking);
        state.finish_gateway_setup();
        assert_eq!(state.gateway_setup, Some(Status::Checking));
        state.receive_gateway_setup(Status::NeedsConsent);
        let mut rt = rune::Runtime::new(state, view, (900.0, 700.0), rune::Env::new(true, 1.0));
        let mut time = 0.0;
        let mut click = |rt: &mut rune::Runtime<UiState>, key: &str| {
            rt.invalidate();
            for _ in 0..25 {
                time += 1.0 / 60.0;
                rt.frame(time);
            }
            let (x, y) = rt
                .find(key)
                .unwrap_or_else(|| panic!("missing {key} in {:?}", rt.state.gateway_setup));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            time += 1.0 / 60.0;
            rt.frame(time);
        };
        click(&mut rt, "gateway-install");
        assert_eq!(rt.state.gateway_setup, Some(Status::Installing));
        rt.state.receive_gateway_setup(Status::Failed);
        rt.state.finish_gateway_setup();
        assert_eq!(rt.state.gateway_setup, Some(Status::Failed));
        click(&mut rt, "gateway-install");
        rt.state.receive_gateway_setup(Status::Ready);
        click(&mut rt, "gateway-done");
        assert_eq!(rt.state.gateway_setup, None);
    }

    #[test]
    fn a_missing_gateway_offers_its_remedy_and_never_displaces_an_install() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let mut layer = Vec::new();
            mount(s, &Kit::neutral(true), &mut layer);
            rune_kit::root(rune::el(), layer)
        }
        let (commands, _) = crate::model::commands::channel();
        let mut state = UiState::new(commands);
        state.receive_gateway_setup(Status::Missing(Remedy::Install));
        let mut rt = rune::Runtime::new(state, view, (900.0, 700.0), rune::Env::new(true, 1.0));
        let mut time = 0.0;
        let mut settle = |rt: &mut rune::Runtime<UiState>| {
            rt.invalidate();
            for _ in 0..25 {
                time += 1.0 / 60.0;
                rt.frame(time);
            }
        };
        settle(&mut rt);
        let (x, y) = rt.find("gateway-install").expect("an install action");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle(&mut rt);
        assert_eq!(rt.state.gateway_setup, Some(Status::Installing));
        // The core keeps saying the gateway is missing while it installs.
        rt.state
            .receive_gateway_setup(Status::Missing(Remedy::Install));
        assert_eq!(rt.state.gateway_setup, Some(Status::Installing));
        rt.state.receive_gateway_setup(Status::Failed);
        rt.state
            .receive_gateway_setup(Status::Missing(Remedy::Install));
        assert_eq!(
            rt.state.gateway_setup,
            Some(Status::Failed),
            "the failure stays to retry"
        );
        // It answers: the gate lifts.
        rt.state.receive_gateway_setup(Status::Existing);
        assert_eq!(rt.state.gateway_setup, None);
        // Installed but stopped: Start, not install (not pressed: it would
        // run this computer's real gateway).
        rt.state
            .receive_gateway_setup(Status::Missing(Remedy::Start));
        settle(&mut rt);
        assert!(rt.find("gateway-start").is_some());
        assert!(rt.find("gateway-install").is_none());
    }
}
