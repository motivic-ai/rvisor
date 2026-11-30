//! Whiteout boundary cases shared by the import (`ingest_hardening.rs`) and pull
//! (`oci_registry.rs`) tests: a whiteout is measured by its target, not by its own name.

use rvisor_image::format::MAX_NAME_LEN;

/// Two layers of empty regular files (whiteouts are regular files) and the outcome: the paths
/// absent and present afterwards, or `None` when the upper layer must be refused.
pub struct WhiteoutCase {
    pub lower: Vec<String>,
    pub upper: Vec<String>,
    pub outcome: Option<(Vec<String>, Vec<String>)>,
}

pub fn whiteout_cases() -> Vec<WhiteoutCase> {
    let n = "n".repeat(MAX_NAME_LEN);
    let dirs = vec![n.as_str(); 15].join("/");
    let at_4095 = format!("{dirs}/{}", "m".repeat(254));
    let dir_4093 = format!("{dirs}/{}", "o".repeat(252));
    let case = |lower: &[&str], upper: &[&str], outcome: Option<(&[&str], &[&str])>| {
        let own = |v: &[&str]| v.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        WhiteoutCase {
            lower: own(lower),
            upper: own(upper),
            outcome: outcome.map(|(absent, present)| (own(absent), own(present))),
        }
    };
    vec![
        // A 255-byte name: its whiteout's own name is 259 bytes.
        case(&[&n], &[&format!(".wh.{n}")], Some((&[&n], &[]))),
        // A 4095-byte path: its whiteout's own path is 4099 bytes.
        case(
            &[&at_4095],
            &[&format!("{dirs}/.wh.{}", "m".repeat(254))],
            Some((&[&at_4095], &[])),
        ),
        // An opaque whiteout in a directory at 4093 bytes: its own path is 4106 bytes.
        case(
            &[&format!("{dir_4093}/f")],
            &[
                &format!("{dir_4093}/.wh..wh..opq"),
                &format!("{dir_4093}/g"),
            ],
            Some((&[&format!("{dir_4093}/f")], &[&format!("{dir_4093}/g")])),
        ),
        // Targets one byte over: a 256-byte name, a 4096-byte path, a directory at 4096 bytes.
        case(&["x"], &[&format!(".wh.{n}n")], None),
        case(&["x"], &[&format!("{dirs}/.wh.{}", "m".repeat(255))], None),
        case(
            &["x"],
            &[&format!("{dirs}/{}/.wh..wh..opq", "o".repeat(255))],
            None,
        ),
    ]
}
