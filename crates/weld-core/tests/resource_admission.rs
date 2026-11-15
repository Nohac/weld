//! Low descriptor limits must reject setup before entering native drivers.
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::{path::Path, process::Command};
use weld_core::dmabuf::composition::SourceCompositor;

#[test]
fn descriptor_pressure_rejects_audio_and_composition_before_native_setup() {
    const CHILD: &str = "WELD_NATIVE_ADMISSION_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(128),
                maximum: limit.maximum,
            },
        )
        .expect("lower child limit");
        let audio = weld_audio::PrivateOutput::new(0xabcd).expect_err("reject audio");
        assert!(
            audio
                .to_string()
                .contains("file descriptor budget exhausted"),
            "{audio:#}"
        );
        let composition = SourceCompositor::new(Path::new("/nonexistent-render-node"))
            .err()
            .expect("reject composition");
        assert!(
            composition
                .to_string()
                .contains("file descriptor budget exhausted"),
            "{composition:#}"
        );
        return;
    }
    let status = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "descriptor_pressure_rejects_audio_and_composition_before_native_setup",
        ])
        .env(CHILD, "1")
        .status()
        .expect("isolated low-limit test");
    assert!(status.success());
}
