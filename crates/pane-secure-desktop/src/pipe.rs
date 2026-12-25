//! A named pipe that never keeps anyone waiting for longer than they agreed to.

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

/// How often `stop` is looked at.
const SLICE: Duration = Duration::from_millis(20);

/// Closed when it is not needed any more.
pub struct Handle(pub HANDLE);

// SAFETY: a number that means the same on every thread.
unsafe impl Send for Handle {}
// SAFETY: as above.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: whoever makes this owns the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Must have been opened with `FILE_FLAG_OVERLAPPED`.
pub struct Pipe {
    pub handle: Handle,
    done: Handle,
    /// Ends every wait once it is set.
    pub stop: Option<Arc<AtomicBool>>,
    /// All waits share one event, so only one thread may use it at a time.
    _one_thread: PhantomData<Cell<()>>,
}

impl Pipe {
    pub fn new(handle: Handle, stop: Option<Arc<AtomicBool>>) -> Result<Self> {
        // SAFETY: a plain call.
        let done = Handle(unsafe { CreateEventW(None, true, false, None)? });
        Ok(Self {
            handle,
            done,
            stop,
            _one_thread: PhantomData,
        })
    }

    /// Runs `begin` and waits until that is done, at most for `limit`. Returns how many bytes it was.
    fn wait(
        &self,
        limit: Option<Duration>,
        begin: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> Result<usize> {
        let deadline = limit.map(|limit| Instant::now() + limit);
        let mut state = OVERLAPPED {
            hEvent: self.done.0,
            ..Default::default()
        };
        if let Err(err) = begin(&mut state)
            && err.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(err.into());
        }
        let mut given_up = false;
        loop {
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            let slice = match (left, &self.stop) {
                (Some(left), Some(_)) => left.min(SLICE),
                (Some(left), None) => left,
                (None, Some(_)) => SLICE,
                (None, None) => Duration::MAX,
            };
            // Rounded up, so that the last bit of time is not spent asking again and again.
            let slice = u32::try_from(slice.as_micros().div_ceil(1000)).unwrap_or(INFINITE);
            // SAFETY: the event lives as long as this.
            if unsafe { WaitForSingleObject(self.done.0, slice) } == WAIT_OBJECT_0 {
                break;
            }
            let stopped = self
                .stop
                .as_ref()
                .is_some_and(|stop| stop.load(Ordering::SeqCst));
            if stopped || left.is_some_and(|left| left.is_zero()) {
                given_up = true;
                // SAFETY: `state` is still there. What was begun is waited for below.
                let _ = unsafe { CancelIoEx(self.handle.0, Some(&state)) };
                break;
            }
        }
        let mut count = 0;
        // Windows uses `state` and the buffer until this returns, also after giving up.
        // SAFETY: as above.
        match unsafe { GetOverlappedResult(self.handle.0, &state, &mut count, true) } {
            Ok(()) => Ok(count as usize),
            Err(_) if given_up => bail!("no answer in time"),
            Err(err) => Err(err.into()),
        }
    }

    /// Waits for someone to connect.
    pub fn accept(&self) -> Result<()> {
        // SAFETY: `wait` keeps the state until it is done.
        let waited = self.wait(None, |state| unsafe {
            ConnectNamedPipe(self.handle.0, Some(state))
        });
        match waited {
            // They were faster, so there was nothing to wait for.
            Err(err)
                if err
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|err| err.code() == ERROR_PIPE_CONNECTED.to_hresult()) =>
            {
                Ok(())
            }
            other => other.map(|_| ()),
        }
    }

    /// Sends whoever is connected away. The next one can come.
    pub fn disconnect(&self) {
        // SAFETY: the pipe is open.
        let _ = unsafe { DisconnectNamedPipe(self.handle.0) };
    }

    /// All of it has to arrive within `limit`.
    pub fn read(&self, buffer: &mut [u8], limit: Duration) -> Result<()> {
        let end = Instant::now() + limit;
        let mut have = 0;
        while have < buffer.len() {
            let left = end.saturating_duration_since(Instant::now());
            let rest = &mut buffer[have..];
            // SAFETY: `wait` keeps buffer and state until it is done.
            let n = self.wait(Some(left), |state| unsafe {
                ReadFile(self.handle.0, Some(rest), None, Some(state))
            })?;
            if n == 0 {
                bail!("the connection is closed");
            }
            have += n;
        }
        Ok(())
    }

    /// All of it has to be taken within `limit`.
    pub fn write(&self, data: &[u8], limit: Duration) -> Result<()> {
        let end = Instant::now() + limit;
        let mut sent = 0;
        while sent < data.len() {
            let left = end.saturating_duration_since(Instant::now());
            // SAFETY: as in `read`.
            let n = self.wait(Some(left), |state| unsafe {
                WriteFile(self.handle.0, Some(&data[sent..]), None, Some(state))
            })?;
            if n == 0 {
                bail!("the connection is closed");
            }
            sent += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_WAIT};
    use windows::core::HSTRING;

    fn server(name: &str) -> (String, Pipe) {
        let name = format!(r"\\.\pipe\pane-test-{name}-{}", std::process::id());
        // SAFETY: a plain call.
        let pipe = unsafe {
            let mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            CreateNamedPipeW(&HSTRING::from(&name), mode, PIPE_WAIT, 1, 64, 64, 0, None)
        };
        assert!(!pipe.is_invalid());
        (name, Pipe::new(Handle(pipe), None).unwrap())
    }

    #[test]
    fn talks_both_ways_and_notices_the_end() {
        let (name, pipe) = server("talk");
        let mut client = OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .unwrap();
        pipe.accept().unwrap();
        let second = Duration::from_secs(1);
        client.write_all(b"ab").unwrap();
        client.write_all(b"c").unwrap();
        let mut three = [0; 3];
        pipe.read(&mut three, second).unwrap();
        assert_eq!(&three, b"abc");
        pipe.write(b"yes", second).unwrap();
        client.read_exact(&mut three).unwrap();
        assert_eq!(&three, b"yes");
        client.write_all(b"z").unwrap();
        drop(client);
        // What was sent before the end still arrives.
        pipe.read(&mut three[..1], second).unwrap();
        assert!(pipe.read(&mut three, second).is_err());
    }

    #[test]
    fn gives_up_in_time() {
        let (name, pipe) = server("silent");
        let stop = Arc::new(AtomicBool::new(false));
        let client = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .open(name)
            .unwrap();
        let client = Handle(HANDLE(client.into_raw_handle()));
        let client = Pipe::new(client, Some(stop.clone())).unwrap();
        pipe.accept().unwrap();
        let began = Instant::now();
        assert!(pipe.read(&mut [0], Duration::from_millis(100)).is_err());
        // More than fits, and nobody takes it.
        assert!(pipe.write(&[0; 4096], Duration::from_millis(100)).is_err());
        assert!((190..900).contains(&began.elapsed().as_millis()));
        let began = Instant::now();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::SeqCst);
            });
            assert!(client.read(&mut [0; 8192], Duration::from_secs(9)).is_err());
        });
        assert!(began.elapsed() < Duration::from_secs(1));
    }
}
