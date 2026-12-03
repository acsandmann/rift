#[cfg(test)]
mod tests {
    use crate::actor::app::{AppInfo, AppThreadHandle};
    use crate::actor::reactor::testing::test_reactor;
    use crate::actor::reactor::{AppState, Event};

    #[test]
    fn duplicate_registration_retains_original_and_terminates_duplicate() {
        let mut reactor = test_reactor();
        let (original, mut original_rx) = AppThreadHandle::channel();
        let (duplicate, mut duplicate_rx) = AppThreadHandle::channel();
        reactor.apps.insert(42, AppState {
            info: AppInfo {
                bundle_id: None,
                localized_name: None,
            },
            handle: original.clone(),
        });
        let launch = |handle| Event::ApplicationLaunched {
            pid: 42,
            info: AppInfo {
                bundle_id: None,
                localized_name: None,
            },
            handle,
            visible_windows: Vec::new(),
            window_server_info: Vec::new(),
            is_frontmost: false,
            main_window: None,
        };
        reactor.handle_event(launch(duplicate.clone()));
        assert!(matches!(
            duplicate_rx.try_recv().unwrap().1,
            crate::actor::app::Request::Terminate
        ));
        reactor.handle_event(launch(original.clone()));
        assert!(original_rx.try_recv().is_err());
        reactor.handle_event(Event::AppActorExited(42, duplicate));
        assert!(reactor.apps[&42].handle.same_actor(&original));
        reactor.handle_event(Event::AppActorExited(42, original));
        assert!(reactor.apps.is_empty());
    }
}
