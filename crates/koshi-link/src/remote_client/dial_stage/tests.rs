//! Tests for the text of each remote dial stage.

use super::*;

#[test]
fn each_dial_stage_reads_its_own_text() {
    assert_eq!(
        format_dial_stage_text(DialStage::FindingTailscaleDevice {
            server_reference: "desk"
        }),
        "looking for desk in Tailscale…"
    );
    assert_eq!(
        format_dial_stage_text(DialStage::Connecting {
            server_label: "desk"
        }),
        "connecting to desk…"
    );
    assert_eq!(
        format_dial_stage_text(DialStage::Authenticating),
        "authenticating…"
    );
    assert_eq!(format_dial_stage_text(DialStage::Attaching), "attaching…");
}
