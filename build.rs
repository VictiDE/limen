//! The revision `--version` reports: src/victi_version.rs (the same file and
//! the same build.rs in every VictiDE program; victi-session's dev/README.md).

#[allow(dead_code)]
#[path = "src/victi_version.rs"]
#[rustfmt::skip]
mod victi_version;

fn main() {
    victi_version::build_script();
}
