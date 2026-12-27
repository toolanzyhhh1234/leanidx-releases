//! Optional same-user MCP sharing over Linux abstract Unix sockets.
//! One stdio process owns the in-memory reader. Even its own calls go
//! through the same queue, keeping loading and generation changes serialized.
use crate::Reader;
use anyhow::Result;
use serde_json::Value;

pub struct Transport<'a> {
    reader: Reader<'a>,
    #[cfg(target_os = "linux")]
    shared: Option<linux::Shared>,
}

impl<'a> Transport<'a> {
    pub fn new(reader: Reader<'a>, share: bool) -> Result<Self> {
        #[cfg(not(target_os = "linux"))]
        anyhow::ensure!(!share, "--share-reader requires Linux");
        #[cfg(target_os = "linux")]
        let shared = share.then(|| linux::Shared::new(&reader)).transpose()?;
        Ok(Self {
            reader,
            #[cfg(target_os = "linux")]
            shared,
        })
    }
    pub fn response(&mut self, req: &Value) -> Value {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &mut self.shared {
            return shared.request(&self.reader, req).unwrap_or_else(|e| {
                serde_json::json!({
                    "ok":false,"version":1,"id":req["id"],"op":req["op"],"generation":null,
                    "error":{"code":"shared_reader_error","message":e.to_string(),"retryable":true}
                })
            });
        }
        self.reader.response(req)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::ReadArgs;
    use rustix::{net, process::geteuid};
    use std::{
        env, fs,
        io::{self, BufRead, BufReader, Read, Write},
        os::{
            linux::net::SocketAddrExt,
            unix::{
                fs::MetadataExt,
                net::{SocketAddr, UnixListener, UnixStream},
            },
        },
        thread,
        time::Duration,
    };

    const REQUEST: usize = 2 << 20;
    const REPLY: usize = 16 << 20;

    fn address(reader: &Reader<'_>) -> Result<String> {
        // Relative model paths, cache overrides and mount namespaces must
        // never accidentally share a reader. Isolate replaced binaries too.
        let exe = fs::metadata("/proc/self/exe")?;
        let config = serde_json::to_vec(&(
            env!("CARGO_PKG_VERSION"),
            env::current_exe()?,
            exe.dev(),
            exe.ino(),
            geteuid().as_raw(),
            fs::read_link("/proc/self/ns/mnt")?,
            env::current_dir()?,
            reader.dir,
            &reader.opts.bundle,
            &reader.opts.ort,
            reader.opts.threads,
            reader.opts.dense_backend,
            (reader.opts.dense_backend == crate::engine::DenseBackend::Cuda)
                .then(|| env::var_os("CUDA_VISIBLE_DEVICES")),
            ["HOME", "XDG_CACHE_HOME", "LEANIDX_CACHE_DIR"].map(env::var_os),
        ))?;
        Ok(format!("leanidx-rs-{}", crate::engine::hex(&config)))
    }

    fn check_peer(conn: &UnixStream, uid: u32) -> io::Result<()> {
        if net::sockopt::socket_peercred(conn)?.uid.as_raw() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MCP reader belongs to another user",
            ));
        }
        Ok(())
    }

    fn receive(conn: &UnixStream, limit: usize) -> io::Result<Value> {
        let mut frame = Vec::new();
        BufReader::new(conn)
            .take(limit as u64 + 1)
            .read_until(b'\n', &mut frame)?;
        if frame.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if frame.len() > limit || !frame.ends_with(b"\n") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MCP reader frame",
            ));
        }
        Ok(serde_json::from_slice(&frame)?)
    }

    struct Frame {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl Write for Frame {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.len() > self.limit - self.bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "oversized MCP reader message",
                ));
            }
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn send(mut conn: &UnixStream, value: &Value, limit: usize) -> io::Result<()> {
        // Enforce the cap while encoding so an oversized response can be
        // replaced by a small error frame without sending partial output.
        let mut frame = Frame {
            bytes: Vec::new(),
            limit,
        };
        serde_json::to_writer(&mut frame, value)?;
        frame.write_all(b"\n")?;
        conn.write_all(&frame.bytes)
    }

    fn serve(reader: &mut Reader<'_>, conn: UnixStream) -> io::Result<()> {
        check_peer(&conn, geteuid().as_raw())?;
        conn.set_read_timeout(Some(Duration::from_secs(5)))?;
        conn.set_write_timeout(Some(Duration::from_secs(5)))?;
        let req = receive(&conn, REQUEST)?;
        match send(&conn, &reader.response(&req), REPLY) {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let failure = serde_json::json!({
                    "ok":false,"version":1,"id":req["id"],"op":req["op"],"generation":null,
                    "error":{"code":"shared_reader_error","message":e.to_string(),"retryable":false}
                });
                send(&conn, &failure, REPLY)
            }
            result => result,
        }
    }

    fn call(addr: &str, req: &Value) -> io::Result<Value> {
        let fd = net::socket_with(
            net::AddressFamily::UNIX,
            net::SocketType::STREAM,
            net::SocketFlags::CLOEXEC,
            None,
        )?;
        let conn = UnixStream::from(fd);
        // Set before connect so a full accept queue cannot stall forever.
        conn.set_write_timeout(Some(Duration::from_secs(5)))?;
        conn.set_read_timeout(Some(Duration::from_secs(120)))?;
        net::connect(
            &conn,
            &net::SocketAddrUnix::new_abstract_name(addr.as_bytes())?,
        )?;
        check_peer(&conn, geteuid().as_raw())?;
        send(&conn, req, REQUEST)?;
        receive(&conn, REPLY)
    }

    struct Owner {
        control: UnixListener,
        finished: std::sync::mpsc::Receiver<()>,
    }
    impl Drop for Owner {
        fn drop(&mut self) {
            // Wake accept without leaving a socket file or a daemon behind.
            let _ = net::shutdown(&self.control, net::Shutdown::Read);
            // A stalled peer cannot hold the closing stdio process open.
            let _ = self.finished.recv_timeout(Duration::from_millis(250));
        }
    }

    pub(super) struct Shared {
        addr: String,
        owner: Option<Owner>,
    }
    impl Shared {
        pub(super) fn new(reader: &Reader<'_>) -> Result<Self> {
            Ok(Self {
                addr: address(reader)?,
                owner: None,
            })
        }

        fn elect(&mut self, reader: &Reader<'_>) -> io::Result<()> {
            let addr = SocketAddr::from_abstract_name(self.addr.as_bytes())?;
            let listener = match UnixListener::bind_addr(&addr) {
                Ok(listener) => listener,
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(()),
                Err(e) => return Err(e),
            };
            let control = listener.try_clone()?;
            let args = ReadArgs {
                index: reader.dir.to_owned(),
            };
            let settings = reader.opts.clone();
            let (stopped, finished) = std::sync::mpsc::sync_channel(1);
            thread::Builder::new()
                .name("leanidx-reader".into())
                .spawn(move || {
                    let mut reader = Reader::new(&args, &settings);
                    while let Ok((conn, _)) = listener.accept() {
                        // A disconnected or malformed client must not end the session.
                        let _ = serve(&mut reader, conn);
                    }
                    drop(listener);
                    let _ = stopped.send(());
                })?;
            self.owner = Some(Owner { control, finished });
            Ok(())
        }

        pub(super) fn request(&mut self, reader: &Reader<'_>, req: &Value) -> io::Result<Value> {
            use io::ErrorKind::*;
            for attempt in 0..3 {
                if self.owner.as_ref().is_some_and(|owner| {
                    !matches!(
                        owner.finished.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    )
                }) {
                    self.owner = None;
                }
                if self.owner.is_none() {
                    self.elect(reader)?;
                }
                match call(&self.addr, req) {
                    // These operations are read-only. A client can replace
                    // a departing owner and replay a disconnected call.
                    Err(e)
                        if attempt < 2
                            && matches!(
                                e.kind(),
                                ConnectionRefused | ConnectionReset | BrokenPipe | UnexpectedEof
                            ) =>
                    {
                        self.owner = None;
                        thread::sleep(Duration::from_millis(50));
                    }
                    result => return result,
                }
            }
            unreachable!()
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::Settings;
        use serde_json::json;
        use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

        #[test]
        fn sharing_preserves_score_bits() -> Result<()> {
            let (writer, reader) = UnixStream::pair()?;
            let hits = json!([19.282325744628906_f64, -1.7485838115879855_f64]);
            send(&writer, &hits, REPLY)?;
            assert_eq!(receive(&reader, REPLY)?, hits);
            Ok(())
        }

        #[test]
        fn same_user_only_and_bounded_lines() -> Result<()> {
            let (mut a, b) = UnixStream::pair()?;
            let uid = geteuid().as_raw();
            check_peer(&b, uid)?;
            assert_eq!(
                check_peer(&b, uid.wrapping_add(1)).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(send(&a, &json!("too long"), 4).is_err());
            send(&a, &json!(23), 4)?;
            assert_eq!(receive(&b, 4)?, 23);
            a.write_all(b"too long\n")?;
            assert!(receive(&b, 4).is_err());
            Ok(())
        }

        #[test]
        fn same_config_reuses_one_reader_and_replaces_departing_owner() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let args = ReadArgs {
                index: tmp.path().into(),
            };
            let settings = Settings {
                dense_backend: Default::default(),
                json: true,
                bundle: None,
                ort: None,
                threads: 1,
            };
            let reader = Reader::new(&args, &settings);
            let mut owner = Shared::new(&reader)?;
            let mut client = Shared::new(&reader)?;
            let mut alternate = settings.clone();
            alternate.threads = 2;
            assert_ne!(owner.addr, address(&Reader::new(&args, &alternate))?);
            let mut cuda = settings.clone();
            cuda.dense_backend = crate::engine::DenseBackend::Cuda;
            assert_ne!(owner.addr, address(&Reader::new(&args, &cuda))?);
            let publish = |generation: &str| -> Result<()> {
                let f = fs::File::create(args.index.join("index.lidx"))?;
                let mut zip = ZipWriter::new(f);
                zip.start_file(
                    "manifest",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )?;
                let info = json!({"format":"leanidx-source-2","stemmer":"snowball","generation":generation,
                    "n":0,"profile":"baseline","rankers":{},"files":1,"premises":true,"search_dim":0});
                zip.write_all(&serde_json::to_vec(&info)?)?;
                zip.start_file(
                    "groups",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )?;
                zip.write_all(b"{}")?;
                zip.finish()?;
                Ok(())
            };
            let health = json!({"op":"health"});
            publish(&"a".repeat(32))?;
            assert_eq!(
                owner.request(&reader, &health)?["generation"],
                "a".repeat(32)
            );
            assert!(owner.owner.is_some());
            let addr = SocketAddr::from_abstract_name(owner.addr.as_bytes())?;
            UnixStream::connect_addr(&addr)?.write_all(b"{broken}\n")?;
            let bad = client.request(&reader, &json!({"op":"health","index":"other"}))?;
            assert_eq!(bad["ok"], false);
            assert!(client.owner.is_none());
            publish(&"b".repeat(32))?;
            assert_eq!(
                client.request(&reader, &health)?["generation"],
                "b".repeat(32)
            );
            drop(owner);
            assert_eq!(client.request(&reader, &health)?["ok"], true);
            assert!(client.owner.is_some());
            Ok(())
        }
    }
}
