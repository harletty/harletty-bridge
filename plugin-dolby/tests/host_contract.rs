//! What a host does with a Dolby bridge before any audio, and on which
//! thread: what the combined bridge's `host_initialization_tests` and its
//! small-stack test checked, for this plugin's own bridge.

use harletty_dolby_bridge as plugin;

/// Omniphony's CLI, live input and engine all stop when `presentation` is
/// refused, before any audio: the default and the TrueHD values are taken,
/// anything else is refused.
#[test]
fn the_start_up_presentation_values_are_taken_and_others_refused() {
    let mut bridge = plugin::new_bridge(false);
    for p in ["best", "0", "1", "2", "3"] {
        assert!(
            bridge.configure("presentation".into(), p.into()),
            "presentation {p} refused"
        );
    }
    for p in ["4", "255", "-1", "highest", ""] {
        assert!(
            !bridge.configure("presentation".into(), p.into()),
            "presentation {p:?} accepted"
        );
    }
}

/// After the start-up configuration the bridge waits for audio: not ready,
/// nothing named yet.
#[test]
fn a_configured_bridge_stays_idle_until_audio() {
    let mut bridge = plugin::new_bridge(false);
    assert!(bridge.configure("presentation".into(), "best".into()));
    assert!(bridge.configure("input_codec".into(), "auto".into()));
    assert!(!bridge.is_ready());
    assert_eq!(bridge.source_label().as_str(), "");
    // The router said "idle" here; a plugin names its family from the start.
    assert_eq!(
        bridge.source_family().as_str(),
        bridge_family_dolby::FAMILY_DOLBY
    );
}

/// What the bridge holds by value stays small, so building one costs little
/// stack: decoder state is boxed.
#[test]
fn the_bridge_stack_footprint_stays_small() {
    const BUDGET: usize = 4 * 1024;
    let actual = std::mem::size_of::<
        bridge_common::family::PluginBridge<bridge_family_dolby::DolbyPipeline>,
    >();
    assert!(
        actual <= BUDGET,
        "the Dolby bridge grew to {actual} bytes (budget {BUDGET}); \
         box the newly inlined decoder state instead"
    );
}

/// A bridge is built on a thread sized like mpv's macOS playback thread. A
/// decoder held by value would overflow the guard page here exactly as it
/// did in the field (`SIGBUS` in the bridge's constructor, Omniphony issue
/// #205): box any decoder state added to the family.
#[test]
fn a_bridge_is_built_on_a_macos_sized_playback_thread() {
    const MACOS_PLAYBACK_STACK: usize = 512 * 1024;
    std::thread::Builder::new()
        .stack_size(MACOS_PLAYBACK_STACK)
        .spawn(|| {
            let bridge = plugin::new_bridge(false);
            assert!(!bridge.is_ready());
        })
        .expect("spawn small-stack thread")
        .join()
        .expect("bridge construction overflowed a 512 KiB stack");
}
