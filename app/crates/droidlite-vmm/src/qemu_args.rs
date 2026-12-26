use droidlite_core::{AccelKind, GpuMode};

use crate::{QmpEndpoint, VmError, VmStartSpec};

pub fn build_qemu_args(spec: &VmStartSpec) -> Result<Vec<String>, VmError> {
    if spec.quick_boot_tag.is_some() && spec.config.gpu_mode == GpuMode::Hardware3d {
        return Err(VmError::QuickBootUnsupportedIn3dMode);
    }

    let accel_value = match spec.accel {
        AccelKind::Kvm => "kvm",
        AccelKind::Whpx => "whpx",
        AccelKind::Tcg => "tcg",
    };

    let base_arg = format!(
        "file={},format=raw,if=virtio,readonly=on",
        spec.base_image.to_string_lossy()
    );
    let overlay_arg = format!(
        "file={},format=qcow2,if=virtio",
        spec.overlay_path.to_string_lossy()
    );
    let netdev_arg = format!(
        "user,id=net0,hostfwd=tcp:127.0.0.1:{adb}-:5555,hostfwd=tcp:127.0.0.1:{stream}-:{stream}",
        adb = spec.config.adb_port,
        stream = spec.config.stream_port
    );
    let gpu_arg = match spec.config.gpu_mode {
        GpuMode::Hardware3d => "virtio-gpu-pci,virgl=on",
        GpuMode::Software2d => "virtio-gpu-pci,virgl=off",
    };
    let qmp_arg = match &spec.qmp_endpoint {
        QmpEndpoint::UnixSocket(path) => format!("unix:{},server,nowait", path.to_string_lossy()),
        QmpEndpoint::TcpLoopback { port } => format!("tcp:127.0.0.1:{port},server,nowait"),
    };

    let mut args = vec![
        "-machine".to_string(),
        "q35".to_string(),
        "-accel".to_string(),
        accel_value.to_string(),
        "-cpu".to_string(),
        match spec.accel {
            AccelKind::Tcg => "qemu64".to_string(),
            AccelKind::Kvm | AccelKind::Whpx => "max".to_string(),
        },
        "-m".to_string(),
        spec.config.ram_mb.to_string(),
        "-smp".to_string(),
        spec.config.vcpus.to_string(),
        "-display".to_string(),
        "none".to_string(),
        "-drive".to_string(),
        base_arg,
        "-drive".to_string(),
        overlay_arg,
        "-netdev".to_string(),
        netdev_arg,
        "-device".to_string(),
        "virtio-net-pci,netdev=net0".to_string(),
        "-device".to_string(),
        gpu_arg.to_string(),
        "-qmp".to_string(),
        qmp_arg,
    ];

    if let Some(tag) = &spec.quick_boot_tag {
        args.push("-loadvm".to_string());
        args.push(tag.clone());
    }

    Ok(args)
}
