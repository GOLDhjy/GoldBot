//! GPUI 的 Windows 打开接口只记录日志。这里保留同一套系统操作的返回值，供聊天提示失败。
use std::{mem::size_of, os::windows::fs::MetadataExt, path::Path};

use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
            WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
        },
        UI::{
            Shell::{
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
                SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteExW,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

pub(super) fn invalid_component(name: &str) -> bool {
    // Win32 会忽略末尾的空格和点，设备名即使加上扩展名仍指向设备。
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    name.ends_with(['.', ' '])
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| suffix.chars().count() == 1 && "0123456789¹²³".contains(suffix))
}

pub(super) fn local_metadata(path: &Path) -> Result<std::fs::Metadata, String> {
    // 从盘根开始，避免先访问映射的网络驱动器，或经目录联接跳到远程共享。
    let mut components = path.ancestors().collect::<Vec<_>>();
    let root = components.pop().ok_or("缺少驱动器路径")?;
    let drive = unsafe { GetDriveTypeW(&HSTRING::from(root)) };
    if !matches!(
        drive,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
    ) {
        return Err("无法访问该驱动器。请使用本机磁盘上的文件。".into());
    }
    let mut metadata = super::metadata(root)?;
    for part in components.into_iter().rev() {
        metadata = super::metadata(part)?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err("路径包含文件系统重定向，请直接使用本机文件的实际路径。".into());
        }
    }
    Ok(metadata)
}

pub(super) fn open(path: &Path, reveal: bool) -> Result<(), String> {
    let path = HSTRING::from(path);
    // 后台线程可能已有 COM 单元，只对本次成功初始化的调用做配对清理。
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if init.is_err() && init != RPC_E_CHANGED_MODE {
        return Err(format!("无法初始化文件管理器：{}", init.message()));
    }
    let result = if reveal {
        select(&path).map_err(|err| format!("无法在资源管理器中定位文件：{err}"))
    } else {
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
            lpVerb: w!("open"),
            lpFile: PCWSTR(path.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.map_err(|err| format!("无法打开文件或目录：{err}"))
    };
    if init.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

fn select(path: &HSTRING) -> windows::core::Result<()> {
    // 传单个绝对项目标识，系统打开父目录并选中该项。失败也不调用目标的打开操作。
    let mut item = std::ptr::null_mut();
    unsafe {
        SHParseDisplayName(path, None, &mut item, 0, None)?;
        let result = SHOpenFolderAndSelectItems(item, None, 0);
        CoTaskMemFree(Some(item.cast()));
        result
    }
}
