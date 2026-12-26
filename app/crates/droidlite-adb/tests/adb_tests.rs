use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use droidlite_adb::{
    apply_flutter_performance_tuning, apply_runtime_tuning, build_flutter_emulator_run_args,
    build_flutter_run_args, cleanup_stale_adb_endpoints, find_adb_binary_in,
    find_adb_binary_with_sdk, find_flutter_binary_in, setup_flutter_port_reverses,
    wait_for_boot_completed, wait_for_boot_completed_while,
    wait_for_boot_completed_with_diagnostics, wait_for_flutter_device, wait_for_system_ui_ready,
    collect_boot_diagnostics, probe_boot_progress, AdbClient, AdbDeviceState, AdbError,
    BootDiagSnapshot, CommandOutput, CommandRunner, RuntimeTuningOptions,
};

struct MockCommandRunner {
    calls: RefCell<Vec<(PathBuf, Vec<OsString>)>>,
    responses: RefCell<VecDeque<CommandOutput>>,
}

impl MockCommandRunner {
    fn new(responses: Vec<CommandOutput>) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            responses: RefCell::new(responses.into()),
        }
    }

    fn ok(stdout: &str) -> CommandOutput {
        CommandOutput {
            status_code: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }
}

impl CommandRunner for MockCommandRunner {
    fn run(&self, program: &Path, args: &[OsString]) -> Result<CommandOutput, AdbError> {
        self.calls
            .borrow_mut()
            .push((program.to_path_buf(), args.to_vec()));
        Ok(self
            .responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Self::ok("")))
    }
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("droidlite-adb-{label}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn find_adb_falls_back_to_bundled_dir() {
    let dir = unique_temp_dir("discover");
    let bundled = dir.join("bundled");
    fs::create_dir_all(&bundled).unwrap();
    let name = if cfg!(target_os = "windows") {
        "adb.exe"
    } else {
        "adb"
    };
    let bundled_adb = bundled.join(name);
    fs::write(&bundled_adb, b"").unwrap();

    let found = find_adb_binary_in(Some(OsString::from("").as_os_str()), Some(&bundled)).unwrap();
    assert_eq!(found, bundled_adb);

    let path_dir = dir.join("path_bin");
    fs::create_dir_all(&path_dir).unwrap();
    let path_adb = path_dir.join(name);
    fs::write(&path_adb, b"").unwrap();
    let joined = std::env::join_paths([&path_dir]).unwrap();
    let from_path = find_adb_binary_in(Some(&joined), Some(&bundled)).unwrap();
    assert_eq!(from_path, path_adb);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn connect_distinguishes_device_unauthorized_and_offline() {
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("connected to 127.0.0.1:5557"),
        MockCommandRunner::ok("List of devices attached\n127.0.0.1:5557\tdevice\n"),
        MockCommandRunner::ok("connected to 127.0.0.1:5557"),
        MockCommandRunner::ok("List of devices attached\n127.0.0.1:5557\tunauthorized\n"),
        MockCommandRunner::ok("connected to 127.0.0.1:5557"),
        MockCommandRunner::ok("List of devices attached\n127.0.0.1:5557\toffline\n"),
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);

    assert_eq!(client.connect(5557).unwrap(), AdbDeviceState::Device);
    let unauth = client.connect(5557).unwrap();
    assert_eq!(unauth, AdbDeviceState::Unauthorized);
    assert!(unauth.to_string().contains("Always allow"));
    assert_eq!(client.connect(5557).unwrap(), AdbDeviceState::Offline);
}

#[test]
fn disconnect_sends_exact_loopback_serial() {
    let runner = MockCommandRunner::new(vec![MockCommandRunner::ok("")]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    client.disconnect(5557).unwrap();
    let calls = client.runner().calls.borrow();
    assert_eq!(
        calls[0].1,
        vec![OsString::from("disconnect"), OsString::from("127.0.0.1:5557")]
    );
}

#[test]
fn push_and_forward_pass_exact_adb_args() {
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok(""),
        MockCommandRunner::ok("27183"),
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let local = Path::new("/tmp/scrcpy server 日本語.jar");
    client
        .push("127.0.0.1:5557", local, "/data/local/tmp/scrcpy-server.jar")
        .unwrap();
    client
        .forward_tcp_to_localabstract("127.0.0.1:5557", 27183, "scrcpy")
        .unwrap();

    let calls = client.runner().calls.borrow();
    assert_eq!(
        calls[0].1,
        vec![
            OsString::from("-s"),
            OsString::from("127.0.0.1:5557"),
            OsString::from("push"),
            local.as_os_str().to_os_string(),
            OsString::from("/data/local/tmp/scrcpy-server.jar"),
        ]
    );
    assert_eq!(
        calls[1].1,
        vec![
            OsString::from("-s"),
            OsString::from("127.0.0.1:5557"),
            OsString::from("forward"),
            OsString::from("tcp:27183"),
            OsString::from("localabstract:scrcpy"),
        ]
    );
}

#[test]
fn install_apk_rejects_non_apk_and_preserves_spaces_and_unicode() {
    let runner = MockCommandRunner::new(vec![MockCommandRunner::ok("Success")]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);

    assert!(matches!(
        client.install_apk("127.0.0.1:5557", Path::new("/tmp/readme.txt")),
        Err(AdbError::InvalidApk(_))
    ));

    let apk = Path::new("/tmp/aplikasi saya 日本語.apk");
    client.install_apk("127.0.0.1:5557", apk).unwrap();
    let calls = client.runner().calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1,
        vec![
            OsString::from("-s"),
            OsString::from("127.0.0.1:5557"),
            OsString::from("install"),
            OsString::from("-r"),
            OsString::from("-t"),
            apk.as_os_str().to_os_string(),
        ]
    );
}

#[test]
fn wait_for_boot_completed_polls_and_times_out() {
    let ok_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("1\n"),
    ]);
    let ok_client = AdbClient::new(PathBuf::from("adb"), ok_runner);
    wait_for_boot_completed(
        &ok_client,
        "127.0.0.1:5557",
        Duration::from_millis(200),
        Duration::from_millis(5),
    )
    .unwrap();

    let timeout_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("0\n"),
    ]);
    let timeout_client = AdbClient::new(PathBuf::from("adb"), timeout_runner);
    let err = wait_for_boot_completed(
        &timeout_client,
        "127.0.0.1:5557",
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .unwrap_err();
    assert!(matches!(err, AdbError::BootTimeout { .. }));
}

#[test]
fn wait_for_boot_completed_while_aborts_immediately_when_process_exits() {
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("0\n"),
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let started = std::time::Instant::now();
    let err = wait_for_boot_completed_while(
        &client,
        "emulator-5554",
        Duration::from_secs(30),
        Duration::from_millis(5),
        || Err("SDK emulator exited early with code 1".to_string()),
    )
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(err, AdbError::CommandFailed(ref msg) if msg.contains("exited early with code 1")));
}

#[test]
fn list_devices_verbose_runs_adb_devices_minus_l() {
    let runner = MockCommandRunner::new(vec![MockCommandRunner::ok(
        "List of devices attached\nemulator-5554\toffline transport_id:1\n",
    )]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let out = client.list_devices_verbose().unwrap();
    assert!(out.contains("emulator-5554"));
    let calls = client.runner().calls.borrow();
    assert_eq!(calls[0].1, vec![OsString::from("devices"), OsString::from("-l")]);
}

#[test]
fn wait_for_boot_completed_with_diagnostics_emits_periodic_progress_and_succeeds() {
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("0\n"), // poll 1: getprop sys.boot_completed
        MockCommandRunner::ok("List of devices attached\nemulator-5554\toffline\n"), // diag: adb devices
        MockCommandRunner::ok("1\n"), // poll 2: getprop sys.boot_completed
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let mut diags = Vec::new();
    wait_for_boot_completed_with_diagnostics(
        &client,
        "emulator-5554",
        Duration::from_secs(5),
        Duration::from_millis(5),
        Duration::from_millis(0),
        || Ok(()),
        |line| diags.push(line),
    )
    .unwrap();
    assert_eq!(diags.len(), 1);
    assert!(diags[0].contains("[DIAG "), "unexpected diag: {}", diags[0]);
    assert!(diags[0].contains("adb=offline"), "unexpected diag: {}", diags[0]);

    let probe_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("List of devices attached\nemulator-5554\tdevice\n"),
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("stopped\n"),
        MockCommandRunner::ok("running\n"),
    ]);
    let probe_client = AdbClient::new(PathBuf::from("adb"), probe_runner);
    assert_eq!(
        probe_boot_progress(&probe_client, "emulator-5554"),
        "adb=device boot=0 anim=stopped sf=running"
    );
}

#[test]
fn collect_boot_diagnostics_captures_props_devices_and_highlights_key_logcat_errors() {
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("List of devices attached\nemulator-5554\tdevice product:sdk\n"),
        MockCommandRunner::ok("List of devices attached\nemulator-5554\tdevice\n"),
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("running\n"),
        MockCommandRunner::ok("running\n"),
        MockCommandRunner::ok("1\n"),
        MockCommandRunner::ok("emulation\n"),
        MockCommandRunner::ok(
            "12-26 22:00:01.000  100  100 E BenignTag: minor noise\n\
             12-26 22:00:02.000  200  200 E SurfaceFlinger: EGL init failed\n\
             12-26 22:00:03.000  300  300 F libc: Fatal signal 11\n\
             12-26 22:00:04.000  400  400 E OtherTag: another error\n",
        ),
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let snap: BootDiagSnapshot = collect_boot_diagnostics(&client, "emulator-5554");
    let report = snap.format_full_report();
    assert!(report.contains("product:sdk"));
    assert!(report.contains("sys.boot_completed=0"));
    assert!(report.contains("init.svc.surfaceflinger=running"));
    assert!(report.contains("ro.hardware.egl=emulation"));
    assert!(report.contains("SurfaceFlinger: EGL init failed"));

    let top = snap.highlight_error_lines(2);
    assert_eq!(top.len(), 2);
    assert!(top[0].contains("SurfaceFlinger"));
    assert!(top[1].contains("Fatal signal 11"));
}

#[test]
fn wait_for_boot_completed_with_diagnostics_reports_exit_instead_of_timeout_when_process_dies_mid_poll() {
    let runner = MockCommandRunner::new(vec![MockCommandRunner::ok("0\n")]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let mut checks = 0u32;
    let err = wait_for_boot_completed_with_diagnostics(
        &client,
        "emulator-5554",
        Duration::from_millis(0),
        Duration::from_millis(5),
        Duration::from_secs(60),
        || {
            checks += 1;
            if checks >= 2 {
                Err("SDK emulator exited early with code -1073741819".to_string())
            } else {
                Ok(())
            }
        },
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(err, AdbError::CommandFailed(ref msg) if msg.contains("-1073741819")));
}

#[test]
fn apply_runtime_tuning_sets_zero_animations_and_disables_packages() {
    let runner = MockCommandRunner::new(vec![]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let opts = RuntimeTuningOptions {
        disable_animations: true,
        long_screen_timeout: true,
        disable_packages: vec!["com.android.dialer".to_string()],
    };
    apply_runtime_tuning(&client, "127.0.0.1:5557", &opts).unwrap();

    let calls = client.runner().calls.borrow();
    assert_eq!(calls.len(), 5);
    let joined: Vec<String> = calls
        .iter()
        .map(|(_, args)| {
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    assert!(joined[0].contains("settings put global window_animation_scale 0"));
    assert!(joined[1].contains("settings put global transition_animation_scale 0"));
    assert!(joined[2].contains("settings put global animator_duration_scale 0"));
    assert!(joined[3].contains("settings put system screen_off_timeout 2147483647"));
    assert!(joined[4].contains("pm disable-user --user 0 com.android.dialer"));
}

#[test]
fn list_flutter_devices_parses_machine_json() {
    let json = r#"[
      {"id":"127.0.0.1:5557","name":"DroidLite AOSP 13","targetPlatform":"android-x64"}
    ]"#;
    let runner = MockCommandRunner::new(vec![MockCommandRunner::ok(json)]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let devs = client.list_flutter_devices(Path::new("flutter")).unwrap();
    assert_eq!(devs.len(), 1);
    assert_eq!(devs[0].id, "127.0.0.1:5557");
    assert_eq!(devs[0].target_platform, "android-x64");
}

#[test]
fn find_flutter_binary_falls_back_to_bundled_dir() {
    let dir = unique_temp_dir("flutter-discover");
    let bundled = dir.join("bundled");
    fs::create_dir_all(&bundled).unwrap();
    let name = if cfg!(target_os = "windows") {
        "flutter.bat"
    } else {
        "flutter"
    };
    let bin = bundled.join(name);
    fs::write(&bin, b"").unwrap();

    let found = find_flutter_binary_in(Some(OsString::from("").as_os_str()), Some(&bundled)).unwrap();
    assert_eq!(found, bin);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_for_flutter_device_polls_and_times_out() {
    let ok_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("[]"),
        MockCommandRunner::ok(
            r#"[{"id":"127.0.0.1:5555","name":"DroidLite","targetPlatform":"android-x64"}]"#,
        ),
    ]);
    let ok_client = AdbClient::new(PathBuf::from("adb"), ok_runner);
    let dev = wait_for_flutter_device(
        &ok_client,
        Path::new("flutter"),
        "127.0.0.1:5555",
        Duration::from_millis(200),
        Duration::from_millis(5),
    )
    .unwrap();
    assert_eq!(dev.id, "127.0.0.1:5555");

    let timeout_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("[]"),
        MockCommandRunner::ok("[]"),
    ]);
    let timeout_client = AdbClient::new(PathBuf::from("adb"), timeout_runner);
    assert!(matches!(
        wait_for_flutter_device(
            &timeout_client,
            Path::new("flutter"),
            "127.0.0.1:5555",
            Duration::from_millis(20),
            Duration::from_millis(5),
        ),
        Err(AdbError::BootTimeout { .. })
    ));
}

#[test]
fn cleanup_stale_adb_endpoints_disconnects_offline_only() {
    let offline_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("List of devices attached\n127.0.0.1:5555\toffline\n"),
        MockCommandRunner::ok(""),
    ]);
    let offline_client = AdbClient::new(PathBuf::from("adb"), offline_runner);
    assert_eq!(cleanup_stale_adb_endpoints(&offline_client, 5555).unwrap(), 1);
    assert_eq!(offline_client.runner().calls.borrow().len(), 2);

    let healthy_runner = MockCommandRunner::new(vec![MockCommandRunner::ok(
        "List of devices attached\n127.0.0.1:5555\tdevice\n",
    )]);
    let healthy_client = AdbClient::new(PathBuf::from("adb"), healthy_runner);
    assert_eq!(cleanup_stale_adb_endpoints(&healthy_client, 5555).unwrap(), 0);
    assert_eq!(healthy_client.runner().calls.borrow().len(), 1);
}

#[test]
fn setup_flutter_port_reverses_and_build_run_args() {
    let runner = MockCommandRunner::new(vec![]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    setup_flutter_port_reverses(&client, "127.0.0.1:5555", &[3000, 8080]).unwrap();
    let calls = client.runner().calls.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0].1,
        vec![
            OsString::from("-s"),
            OsString::from("127.0.0.1:5555"),
            OsString::from("reverse"),
            OsString::from("tcp:3000"),
            OsString::from("tcp:3000"),
        ]
    );
    assert_eq!(
        calls[1].1,
        vec![
            OsString::from("-s"),
            OsString::from("127.0.0.1:5555"),
            OsString::from("reverse"),
            OsString::from("tcp:8080"),
            OsString::from("tcp:8080"),
        ]
    );

    let run_args = build_flutter_run_args("127.0.0.1:5555", &["--hot".to_string()]);
    assert_eq!(
        run_args,
        vec![
            OsString::from("run"),
            OsString::from("-d"),
            OsString::from("127.0.0.1:5555"),
            OsString::from("--hot"),
        ]
    );
}

#[test]
fn apply_flutter_performance_tuning_includes_stay_on_and_skiagl() {
    let runner = MockCommandRunner::new(vec![]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    apply_flutter_performance_tuning(&client, "127.0.0.1:5555").unwrap();
    let calls = client.runner().calls.borrow();
    let joined: Vec<String> = calls
        .iter()
        .map(|(_, args)| {
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    assert!(joined
        .iter()
        .any(|c| c.contains("settings put global stay_on_while_plugged_in 7")));
    assert!(joined
        .iter()
        .any(|c| c.contains("setprop debug.hwui.renderer skiagl")));
    assert!(joined
        .iter()
        .any(|c| c.contains("settings put global verifier_verify_adb_installs 0")));
    assert!(joined
        .iter()
        .any(|c| c.contains("settings put global package_verifier_enable 0")));
    assert!(joined
        .iter()
        .any(|c| c.contains("settings put secure anr_show_background 0")));
    assert!(joined
        .iter()
        .any(|c| c.contains("wm dismiss-keyguard")));
}

#[test]
fn wait_for_system_ui_ready_polls_until_display_focus_and_degrades_gracefully_on_timeout() {
    let ok_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("1\n"),
        MockCommandRunner::ok("WINDOW MANAGER DISPLAY CONTENTS\n  mCurrentFocus=Window{... com.android.launcher3}\n"),
    ]);
    let ok_client = AdbClient::new(PathBuf::from("adb"), ok_runner);
    assert!(wait_for_system_ui_ready(
        &ok_client,
        "emulator-5554",
        Duration::from_millis(200),
        Duration::from_millis(5),
    )
    .unwrap());

    let empty_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("0\n"),
        MockCommandRunner::ok("0\n"),
    ]);
    let empty_client = AdbClient::new(PathBuf::from("adb"), empty_runner);
    assert!(!wait_for_system_ui_ready(
        &empty_client,
        "emulator-5554",
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .unwrap());

    // Boot complete but dumpsys returns empty string (stripped image / not ready yet).
    let blank_dumpsys_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("1\n"),
        MockCommandRunner::ok(""),
        MockCommandRunner::ok("1\n"),
        MockCommandRunner::ok(""),
    ]);
    let blank_client = AdbClient::new(PathBuf::from("adb"), blank_dumpsys_runner);
    assert!(!wait_for_system_ui_ready(
        &blank_client,
        "emulator-5554",
        Duration::from_millis(15),
        Duration::from_millis(5),
    )
    .unwrap());

    // Boot complete but dumpsys fails with non-zero exit code.
    let err_dumpsys_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("1\n"),
        CommandOutput {
            status_code: 1,
            stdout: String::new(),
            stderr: "Can't find service: window".to_string(),
        },
        MockCommandRunner::ok("1\n"),
        CommandOutput {
            status_code: 1,
            stdout: String::new(),
            stderr: "Can't find service: window".to_string(),
        },
    ]);
    let err_client = AdbClient::new(PathBuf::from("adb"), err_dumpsys_runner);
    assert!(!wait_for_system_ui_ready(
        &err_client,
        "emulator-5554",
        Duration::from_millis(15),
        Duration::from_millis(5),
    )
    .unwrap());

    // Boot complete and dumpsys contains "Display:" fallback without mCurrentFocus.
    let display_only_runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok("1\n"),
        MockCommandRunner::ok("WINDOW MANAGER DISPLAY CONTENTS\n  Display: mDisplayId=0\n"),
    ]);
    let display_client = AdbClient::new(PathBuf::from("adb"), display_only_runner);
    assert!(wait_for_system_ui_ready(
        &display_client,
        "emulator-5554",
        Duration::from_millis(200),
        Duration::from_millis(5),
    )
    .unwrap());
}

#[test]
fn apply_flutter_performance_tuning_ignores_optional_setting_failures() {
    let fail = || CommandOutput {
        status_code: 1,
        stdout: String::new(),
        stderr: "setting unavailable".to_string(),
    };
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok(""), // window_animation_scale
        MockCommandRunner::ok(""), // transition_animation_scale
        MockCommandRunner::ok(""), // animator_duration_scale
        MockCommandRunner::ok(""), // screen_off_timeout
        MockCommandRunner::ok(""), // stay_on_while_plugged_in
        MockCommandRunner::ok(""), // debug.hwui.renderer skiagl
        fail(),                    // verifier_verify_adb_installs
        fail(),                    // package_verifier_enable
        fail(),                    // anr_show_background
        fail(),                    // wm dismiss-keyguard
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    apply_flutter_performance_tuning(&client, "emulator-5554").unwrap();
    let calls = client.runner().calls.borrow();
    assert_eq!(calls.len(), 10);
}

#[test]
fn build_flutter_emulator_run_args_disables_impeller_unless_user_overrides() {
    let default_args = build_flutter_emulator_run_args("emulator-5554", &[]);
    assert!(default_args.contains(&OsString::from("--no-enable-impeller")));

    let keep_impeller =
        build_flutter_emulator_run_args("emulator-5554", &["--enable-impeller".to_string()]);
    assert!(!keep_impeller.contains(&OsString::from("--no-enable-impeller")));
    assert!(keep_impeller.contains(&OsString::from("--enable-impeller")));

    let explicit_off =
        build_flutter_emulator_run_args("emulator-5554", &["--no-enable-impeller".to_string()]);
    assert_eq!(
        explicit_off
            .iter()
            .filter(|a| *a == "--no-enable-impeller")
            .count(),
        1
    );
}

#[test]
fn find_adb_binary_with_sdk_prefers_android_sdk_platform_tools() {
    let dir = unique_temp_dir("sdk-adb");
    let sdk = dir.join("Android").join("Sdk");
    let pt = sdk.join("platform-tools");
    fs::create_dir_all(&pt).unwrap();
    let name = if cfg!(target_os = "windows") {
        "adb.exe"
    } else {
        "adb"
    };
    let sdk_adb = pt.join(name);
    fs::write(&sdk_adb, b"").unwrap();

    let path_dir = dir.join("path_bin");
    fs::create_dir_all(&path_dir).unwrap();
    fs::write(path_dir.join(name), b"").unwrap();
    let joined = std::env::join_paths([&path_dir]).unwrap();

    let found = find_adb_binary_with_sdk(Some(&joined), Some(&sdk), None, None, None, None).unwrap();
    assert_eq!(found, sdk_adb);

    let from_local = find_adb_binary_with_sdk(Some(&joined), None, None, Some(&dir), None, None).unwrap();
    assert_eq!(from_local, sdk_adb);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn connect_with_retry_succeeds_after_initial_disconnected_attempt() {
    let runner = MockCommandRunner::new(vec![
        MockCommandRunner::ok(""), // start-server
        MockCommandRunner::ok("cannot connect"),
        MockCommandRunner::ok("List of devices attached\n"),
        MockCommandRunner::ok("connected to 127.0.0.1:5555"),
        MockCommandRunner::ok("List of devices attached\n127.0.0.1:5555\tdevice\n"),
    ]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let state = client
        .connect_with_retry(5555, 3, Duration::from_millis(5))
        .unwrap();
    assert_eq!(state, AdbDeviceState::Device);
}

#[test]
fn emu_command_passes_exact_serial_and_args() {
    let runner = MockCommandRunner::new(vec![MockCommandRunner::ok("OK\n")]);
    let client = AdbClient::new(PathBuf::from("adb"), runner);
    let out = client
        .emu_command("emulator-5554", &["avd", "snapshot", "save", "droidlite_ready"])
        .unwrap();
    assert_eq!(out, "OK\n");
    let calls = client.runner().calls.borrow();
    assert_eq!(
        calls[0].1,
        vec![
            OsString::from("-s"),
            OsString::from("emulator-5554"),
            OsString::from("emu"),
            OsString::from("avd"),
            OsString::from("snapshot"),
            OsString::from("save"),
            OsString::from("droidlite_ready"),
        ]
    );
}
