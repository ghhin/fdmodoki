//! ごみ箱へ移す（IFileOperation）。
//!
//! SHFileOperation の FOF_ALLOWUNDO は、ごみ箱の無いドライブ（ネットワークドライブなど）や
//! ごみ箱に入らない大きさのものを、何も言わずに完全に消してしまう。
//! IFileOperation なら削除の直前（PreDeleteItem）に「ごみ箱へ入るか」が分かるので、
//! 入らないものはそこで断り、完全には消さない。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::{implement, Ref, Result, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::UI::Shell::*;

pub enum Recycled {
    Done,
    /// ごみ箱に入らないので消さなかった
    NotRecyclable,
    Failed(String),
}

#[implement(IFileOperationProgressSink)]
struct Sink {
    refused: Arc<AtomicBool>,
}

impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn PreDeleteItem(&self, dwflags: u32, _item: Ref<IShellItem>) -> Result<()> {
        if dwflags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            // ごみ箱へ入らず完全に消えるところなので断る
            self.refused.store(true, Ordering::Relaxed);
            return Err(HRESULT::from_win32(ERROR_CANCELLED.0).into());
        }
        Ok(())
    }
    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<IShellItem>) -> Result<()> {
        Ok(())
    }
    fn PreMoveItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostMoveItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<IShellItem>) -> Result<()> {
        Ok(())
    }
    fn PreCopyItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostCopyItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<IShellItem>) -> Result<()> {
        Ok(())
    }
    fn PostDeleteItem(&self, _: u32, _: Ref<IShellItem>, _: HRESULT, _: Ref<IShellItem>) -> Result<()> {
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR, _: &PCWSTR, _: u32, _: HRESULT, _: Ref<IShellItem>) -> Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

/// `path` をごみ箱へ移す。owner は Windows が何か出すときの持ち主ウィンドウ（0 なら無し）
pub fn recycle(path: &Path, owner: isize) -> Recycled {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let refused = Arc::new(AtomicBool::new(false));
        let r = (|| -> Result<bool> {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            op.SetOperationFlags(FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOFX_EARLYFAILURE | FOFX_RECYCLEONDELETE)?;
            if owner != 0 {
                op.SetOwnerWindow(HWND(owner as _))?;
            }
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
            let sink: IFileOperationProgressSink = Sink { refused: refused.clone() }.into();
            op.DeleteItem(&item, &sink)?;
            let done = op.PerformOperations();
            if refused.load(Ordering::Relaxed) {
                return Ok(false);
            }
            done?;
            Ok(!op.GetAnyOperationsAborted()?.as_bool())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        match r {
            _ if refused.load(Ordering::Relaxed) => Recycled::NotRecyclable,
            Ok(true) => Recycled::Done,
            Ok(false) => Recycled::Failed("中止されました".into()),
            Err(e) => {
                let m = e.message();
                Recycled::Failed(if m.is_empty() { format!("エラー 0x{:08X}", e.code().0) } else { format!("{}（0x{:08X}）", m.trim(), e.code().0) })
            }
        }
    }
}
