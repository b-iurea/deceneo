#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The sensors, read from directories like the ones of node B.

mod support;

use std::fs;

use deceneo_agent::telemetry::{Reader, Sources};
use support::*;

fn reader(node: &FakeNode) -> Reader {
    Reader::new(sources(node))
}

fn sources(node: &FakeNode) -> Sources {
    Sources {
        sysfs: node.sysfs(),
        proc: node.proc(),
        os_release: node.os_release(),
        lan_interface: "enp1s0".to_owned(),
    }
}

#[test]
fn reads_what_node_b_has() {
    let node = FakeNode::new();
    let telemetry = reader(&node).read();
    assert_eq!(telemetry.cpu_temp_c, Some(47.125));
    assert_eq!(telemetry.gpu_temp_c, Some(37.0));
    assert_eq!(telemetry.gpu_busy_percent, Some(0.0));
    assert_eq!(telemetry.package_power_w, Some(31.56));
    assert_eq!(
        telemetry.power_source.as_deref(),
        Some("amdgpu PPT (power1_average)")
    );
    assert_eq!(telemetry.mem_total_bytes, Some(131_072_000 * 1024));
    assert_eq!(
        telemetry.mem_used_bytes,
        Some((131_072_000 - 100_000_000) * 1024)
    );
    assert_eq!(telemetry.kernel.as_deref(), Some("7.0.0-56-generic"));
    assert_eq!(telemetry.os.as_deref(), Some("Ubuntu 26.04.1 LTS"));
    assert_eq!(telemetry.bios.as_deref(), Some("1.23 (12/10/2026)"));
    assert_eq!(telemetry.uptime_s, Some(1234));
    assert_eq!(telemetry.wake_on_lan, Some(true));
    // The manufacturer did not fill it in.
    assert_eq!(telemetry.board, None);
}

#[test]
fn sensors_are_found_by_name_whatever_their_number() {
    let node = FakeNode::new();
    let hwmon = node.sysfs().join("class/hwmon");
    // The other way round, and with other sensors before and after.
    fs::rename(hwmon.join("hwmon4"), hwmon.join("swap")).unwrap();
    fs::rename(hwmon.join("hwmon6"), hwmon.join("hwmon4")).unwrap();
    fs::rename(hwmon.join("swap"), hwmon.join("hwmon6")).unwrap();
    node.write("sys/class/hwmon/hwmon0/name", "nvme\n");
    node.write("sys/class/hwmon/hwmon0/temp1_input", "99000\n");
    let drm = node.sysfs().join("class/drm");
    fs::rename(drm.join("card1"), drm.join("card7")).unwrap();
    node.write("sys/class/drm/card7/device/gpu_busy_percent", "83\n");
    // A connector is not a card.
    node.write("sys/class/drm/card7-DP-1/device/gpu_busy_percent", "12\n");

    let telemetry = reader(&node).read();
    assert_eq!(telemetry.cpu_temp_c, Some(47.125));
    assert_eq!(telemetry.gpu_temp_c, Some(37.0));
    assert_eq!(telemetry.gpu_busy_percent, Some(83.0));
}

#[test]
fn the_labels_choose_among_the_sensors_of_a_chip() {
    let node = FakeNode::new();
    // Tctl is not always the first one.
    node.write("sys/class/hwmon/hwmon4/temp1_label", "Tccd1\n");
    node.write("sys/class/hwmon/hwmon4/temp3_input", "61000\n");
    node.write("sys/class/hwmon/hwmon4/temp3_label", "Tctl\n");
    node.write("sys/class/hwmon/hwmon6/temp1_label", "junction\n");
    node.write("sys/class/hwmon/hwmon6/temp2_input", "42000\n");
    node.write("sys/class/hwmon/hwmon6/temp2_label", "edge\n");
    let telemetry = reader(&node).read();
    assert_eq!(telemetry.cpu_temp_c, Some(61.0));
    assert_eq!(telemetry.gpu_temp_c, Some(42.0));
}

#[test]
fn the_power_source_names_the_sensor_used() {
    let node = FakeNode::new();
    node.remove("sys/class/hwmon/hwmon6/power1_average");
    let telemetry = reader(&node).read();
    assert_eq!(telemetry.package_power_w, Some(30.0));
    assert_eq!(
        telemetry.power_source.as_deref(),
        Some("amdgpu PPT (power1_input)")
    );

    node.remove("sys/class/hwmon/hwmon6/power1_input");
    let telemetry = reader(&node).read();
    assert_eq!(telemetry.package_power_w, None);
    assert_eq!(telemetry.power_source, None);
}

#[test]
fn a_missing_file_is_none() {
    let node = FakeNode::new();
    for path in ["sys", "proc", "os-release"] {
        node.remove(path);
    }
    let mut reader = reader(&node);
    reader.read();
    let telemetry = reader.read();
    assert_eq!(telemetry, deceneo_proto::Telemetry::default());
}

#[test]
fn a_value_that_makes_no_sense_is_none() {
    let node = FakeNode::new();
    for path in [
        "sys/class/hwmon/hwmon4/temp1_input",
        "sys/class/drm/card1/device/gpu_busy_percent",
        "sys/class/net/enp1s0/device/power/wakeup",
        "proc/uptime",
        "proc/meminfo",
        "proc/stat",
    ] {
        node.write(path, "what?\n");
    }
    let mut reader = reader(&node);
    reader.read();
    let telemetry = reader.read();
    assert_eq!(telemetry.cpu_temp_c, None);
    assert_eq!(telemetry.gpu_busy_percent, None);
    assert_eq!(telemetry.wake_on_lan, None);
    assert_eq!(telemetry.uptime_s, None);
    assert_eq!(telemetry.mem_total_bytes, None);
    assert_eq!(telemetry.mem_used_bytes, None);
    assert_eq!(telemetry.cpu_percent, None);
    // One bad file does not spoil the others.
    assert_eq!(telemetry.gpu_temp_c, Some(37.0));
}

#[test]
fn the_board_is_reported_when_the_manufacturer_wrote_it() {
    let node = FakeNode::new();
    node.write("sys/class/dmi/id/board_name", "FP8-X1\n");
    // Half a name is still a name.
    assert_eq!(reader(&node).read().board.as_deref(), Some("FP8-X1"));
    node.write("sys/class/dmi/id/board_vendor", "Acme\n");
    assert_eq!(reader(&node).read().board.as_deref(), Some("Acme FP8-X1"));
    for filler in ["To be filled by O.E.M.", "", "Not Specified"] {
        node.write("sys/class/dmi/id/board_name", filler);
        node.write("sys/class/dmi/id/board_vendor", filler);
        assert_eq!(reader(&node).read().board, None, "{filler:?}");
    }
}

#[test]
fn the_processor_use_is_the_one_since_the_last_reading() {
    let node = FakeNode::new();
    // user nice system idle iowait irq softirq steal
    node.write(
        "proc/stat",
        "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 1 1 1 1\n",
    );
    let mut reader = reader(&node);
    // One reading alone says how busy it has been since the boot, not now.
    assert_eq!(reader.read().cpu_percent, None);
    // 100 more ticks: 25 of work, 65 idle, 10 waiting for the disk.
    node.write("proc/stat", "cpu  120 0 105 865 10 0 0 0 0 0\n");
    assert_eq!(reader.read().cpu_percent, Some(25.0));
    // No time has passed: nothing to divide by.
    assert_eq!(reader.read().cpu_percent, None);
}

#[test]
fn wake_on_lan_is_read_from_the_card_of_the_settings() {
    let node = FakeNode::new();
    let mut sources = sources(&node);
    assert_eq!(sources.wake_on_lan(), Some(true));
    sources.lan_interface = "eno1".to_owned();
    assert_eq!(sources.wake_on_lan(), Some(false));
    // A virtual interface has no such file.
    sources.lan_interface = "vpn0".to_owned();
    assert_eq!(sources.wake_on_lan(), None);
}

#[test]
fn disks_are_the_mounted_local_ones() {
    let node = FakeNode::new();
    let data = node.dir().join("data");
    fs::create_dir(&data).unwrap();
    node.write(
        "proc/mounts",
        &format!(
            "/dev/nvme1n1p2 / ext4 rw 0 0\n/dev/nvme0n1p1 {} ext4 rw 0 0\n\
             /dev/sdz1 /nonexistent ext4 rw 0 0\nproc /proc proc rw 0 0\n",
            data.display()
        ),
    );
    let disks = reader(&node).read().disks.unwrap();
    let mounts: Vec<&str> = disks.iter().map(|disk| disk.mount.as_str()).collect();
    // The one that cannot be read is left out.
    assert_eq!(mounts, ["/", data.to_str().unwrap()]);
    assert!(disks.iter().all(|disk| disk.total_bytes > 0));

    // Read, and there are none.
    node.write("proc/mounts", "proc /proc proc rw 0 0\n");
    assert_eq!(reader(&node).read().disks, Some(Vec::new()));
}

#[test]
fn the_name_and_the_kernel_come_from_proc() {
    let node = FakeNode::new();
    let sources = sources(&node);
    assert_eq!(sources.hostname().as_deref(), Some("node-a.example"));
    assert_eq!(sources.kernel().as_deref(), Some("7.0.0-56-generic"));
    assert_eq!(sources.uptime_s(), Some(1234));
}
