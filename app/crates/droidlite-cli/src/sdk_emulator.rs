use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;

use droidlite_vmm::{configure_command_for_guard, ProcessGuard};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkAvdSpec {
    pub avd_name: String,
    pub sdk_root: PathBuf,
    pub avd_home: PathBuf,
    pub api_target: String,
    pub sysdir_rel: String,
    pub tag_id: String,
    pub ram_mb: u32,
    pub vcpus: u32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub console_port: u16,
}

pub fn prepare_sdk_avd(spec: &SdkAvdSpec) -> Result<PathBuf, String> {
    fs::create_dir_all(&spec.avd_home)
        .map_err(|e| format!("Failed creating AVD home {}: {e}", spec.avd_home.display()))?;
    let avd_dir = spec.avd_home.join(format!("{}.avd", spec.avd_name));
    fs::create_dir_all(&avd_dir)
        .map_err(|e| format!("Failed creating AVD dir {}: {e}", avd_dir.display()))?;

    let ini_path = spec.avd_home.join(format!("{}.ini", spec.avd_name));
    let ini_body = format!(
        "avd.ini.encoding=UTF-8\npath={}\ntarget={}\n",
        avd_dir.display(),
        spec.api_target
    );
    fs::write(&ini_path, ini_body)
        .map_err(|e| format!("Failed writing {}: {e}", ini_path.display()))?;

    let cfg_path = avd_dir.join("config.ini");
    let sysdir = if spec.sysdir_rel.ends_with('/') {
        spec.sysdir_rel.clone()
    } else {
        format!("{}/", spec.sysdir_rel)
    };
    let cfg_body = format!(
        "AvdId={name}\n\
         PlayStore.enabled=false\n\
         abi.type=x86_64\n\
         avd.ini.displayname=DroidLite\n\
         avd.ini.encoding=UTF-8\n\
         disk.dataPartition.size=4096M\n\
         fastboot.forceColdBoot=yes\n\
         hw.accelerometer=no\n\
         hw.audioInput=no\n\
         hw.audioOutput=no\n\
         hw.camera.back=none\n\
         hw.camera.front=none\n\
         hw.cpu.arch=x86_64\n\
         hw.cpu.ncore={cores}\n\
         hw.gpu.enabled=yes\n\
         hw.gpu.mode=auto\n\
         hw.keyboard=yes\n\
         hw.lcd.density={dpi}\n\
         hw.lcd.height={height}\n\
         hw.lcd.width={width}\n\
         hw.ramSize={ram}\n\
         hw.sdCard=no\n\
         image.sysdir.1={sysdir}\n\
         tag.display={tag}\n\
         tag.id={tag}\n",
        name = spec.avd_name,
        cores = spec.vcpus.max(1),
        dpi = spec.dpi,
        height = spec.height,
        width = spec.width,
        ram = spec.ram_mb,
        sysdir = sysdir,
        tag = spec.tag_id,
    );
    fs::write(&cfg_path, cfg_body)
        .map_err(|e| format!("Failed writing {}: {e}", cfg_path.display()))?;
    Ok(avd_dir)
}

pub fn build_sdk_emulator_args(spec: &SdkAvdSpec) -> Vec<String> {
    vec![
        "-avd".to_string(),
        spec.avd_name.clone(),
        "-no-window".to_string(),
        "-no-boot-anim".to_string(),
        "-no-audio".to_string(),
        "-no-snapshot-save".to_string(),
        "-gpu".to_string(),
        "auto".to_string(),
        "-memory".to_string(),
        spec.ram_mb.to_string(),
        "-cores".to_string(),
        spec.vcpus.max(1).to_string(),
        "-port".to_string(),
        spec.console_port.to_string(),
    ]
}

pub struct SdkEmulatorProcess {
    child: Option<Child>,
    guard: Option<ProcessGuard>,
    console_port: u16,
}

impl SdkEmulatorProcess {
    pub fn spawn(
        emulator_bin: &Path,
        spec: &SdkAvdSpec,
        on_log: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        prepare_sdk_avd(spec)?;
        let args = build_sdk_emulator_args(spec);
        let mut cmd = Command::new(emulator_bin);
        cmd.args(&args)
            .env("ANDROID_SDK_ROOT", &spec.sdk_root)
            .env("ANDROID_HOME", &spec.sdk_root)
            .env("ANDROID_AVD_HOME", &spec.avd_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(parent) = emulator_bin.parent() {
            if parent.is_dir() {
                cmd.current_dir(parent);
            }
        }
        configure_command_for_guard(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to launch {}: {e}", emulator_bin.display()))?;
        let guard = ProcessGuard::attach(&child).ok();

        let cb = std::sync::Arc::new(on_log);
        if let Some(stdout) = child.stdout.take() {
            let cb_out = std::sync::Arc::clone(&cb);
            thread::spawn(move || forward_reader(stdout, cb_out));
        }
        if let Some(stderr) = child.stderr.take() {
            let cb_err = std::sync::Arc::clone(&cb);
            thread::spawn(move || forward_reader(stderr, cb_err));
        }

        Ok(Self {
            child: Some(child),
            guard,
            console_port: spec.console_port,
        })
    }

    pub fn serial(&self) -> String {
        format!("emulator-{}", self.console_port)
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.guard = None;
    }
}

impl Drop for SdkEmulatorProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn forward_reader<R: Read>(mut reader: R, cb: std::sync::Arc<dyn Fn(String) + Send + Sync>) {
    let mut buf = [0u8; 512];
    let mut line = Vec::<u8>::new();
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        if !line.is_empty() {
                            let s = String::from_utf8_lossy(&line).trim().to_string();
                            if !s.is_empty() {
                                cb(format!("[VM] {s}"));
                            }
                            line.clear();
                        }
                    } else {
                        line.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }
}
