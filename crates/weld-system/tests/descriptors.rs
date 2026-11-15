use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::process::Command;
use weld_system::DescriptorReservation;

#[test]
fn low_limit_rejects_setup_and_released_reservations_restore_capacity() {
    const CHILD: &str = "WELD_DESCRIPTOR_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(256),
                maximum: limit.maximum,
            },
        )
        .expect("lower child soft limit");
        assert!(DescriptorReservation::new("create Vulkan device", 256).is_err());
        let reservation = DescriptorReservation::new("start audio", 96).expect("initial budget");
        assert!(DescriptorReservation::new("start concurrent audio", 96).is_err());
        drop(reservation);
        assert!(DescriptorReservation::new("start later audio", 96).is_ok());
        return;
    }
    let status = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "low_limit_rejects_setup_and_released_reservations_restore_capacity",
        ])
        .env(CHILD, "1")
        .status()
        .expect("isolated limit test");
    assert!(status.success());
}
