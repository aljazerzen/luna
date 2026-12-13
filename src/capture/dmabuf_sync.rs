//! Implicit-sync bridging for DMA-BUFs (Linux ≥ 5.20 / 6.0):
//! `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` takes the buffer's pending write fence as a
//! sync_file, `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` attaches our read fence so the
//! producer's next write waits for it.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};

const DMA_BUF_SYNC_READ: u32 = 1 << 0;

#[repr(C)]
struct SyncFileArg {
	flags: u32,
	fd: i32,
}

// _IOWR('b', 2, struct dma_buf_export_sync_file)
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
// _IOW('b', 3, struct dma_buf_import_sync_file)
const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong = 0x4008_6203;

/// The fence a reader has to wait on before reading `dmabuf`.
pub fn export_read_fence(dmabuf: BorrowedFd<'_>) -> io::Result<OwnedFd> {
	let mut arg = SyncFileArg {
		flags: DMA_BUF_SYNC_READ,
		fd: -1,
	};
	let ret = unsafe { libc::ioctl(dmabuf.as_raw_fd(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut arg) };
	if ret != 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
}

/// Attach `fence` as a read on `dmabuf`: implicit-sync writers wait for it.
pub fn import_read_fence(dmabuf: BorrowedFd<'_>, fence: OwnedFd) -> io::Result<()> {
	let fence = fence.into_raw_fd();
	let mut arg = SyncFileArg {
		flags: DMA_BUF_SYNC_READ,
		fd: fence,
	};
	let ret = unsafe { libc::ioctl(dmabuf.as_raw_fd(), DMA_BUF_IOCTL_IMPORT_SYNC_FILE, &mut arg) };
	let result = if ret != 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	};
	// The kernel takes a reference to the fence; our fd stays ours.
	unsafe { libc::close(fence) };
	result
}

/// Wait until a sync_file signals.
pub fn wait(fence: BorrowedFd<'_>, timeout: std::time::Duration) -> Result<(), String> {
	let mut pfd = libc::pollfd {
		fd: fence.as_raw_fd(),
		events: libc::POLLIN,
		revents: 0,
	};
	match unsafe { libc::poll(&mut pfd, 1, timeout.as_millis() as libc::c_int) } {
		1.. => Ok(()),
		0 => Err(format!("a fence did not signal within {timeout:?}")),
		_ => Err(format!("poll on a fence failed: {}", io::Error::last_os_error())),
	}
}
