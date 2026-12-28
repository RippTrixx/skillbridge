//! HOST SERVICES for mining/verify boxes (generic; the box recipe names them).
//!
//! A mining or verify box has NO network once its install step is done. A
//! box recipe (the cartridge's run config) may declare host services it needs,
//! e.g. `[[host_service]] name = "adb", port = 5037`. For those, and nothing
//! else, the engine:
//! 1. runs a relay on the host: a unix socket `<dir>/<port>.sock` that
//!    connects to `127.0.0.1:<port>` on the host (the service itself);
//! 2. mounts `<dir>` read-only into the box at `/run/sb-host`;
//! 3. after the network is taken away, starts a tiny relay inside the box on
//!    `127.0.0.1:<port>` -> `/run/sb-host/<port>.sock`, so the program finds
//!    the service where it always looks (adb: 127.0.0.1:5037).
//!
//! The box can reach exactly those host ports and nothing else (no internet,
//! no other host port, no keys). The relay lives as long as its guard (one
//! mining job or one verify batch).

use std::path::{Path, PathBuf};

/// Where the host relay sockets are mounted in the box.
pub const BOX_DIR: &str = "/run/sb-host";

/// One declared host service.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HostService {
    pub name: String,
    pub port: u16,
    /// The host class this service makes reachable (e.g. `android-device`).
    #[serde(default)]
    pub reach: Option<String>,
}

/// Keeps a job's host relays running; dropping it stops them and removes the socket dir.
pub struct Guard {
    pub dir: PathBuf,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Guard {
    /// The box mount for these relays: (host dir, box path), read-only.
    pub fn mount(&self) -> (PathBuf, String) {
        (self.dir.clone(), BOX_DIR.to_string())
    }
}

/// Start the host relays of `services` (None when there are none).
pub fn start(tag: &str, services: &[HostService]) -> std::io::Result<Option<Guard>> {
    if services.is_empty() {
        return Ok(None);
    }
    let dir = std::env::temp_dir().join("sb-host").join(format!("{tag}-{}-{}", std::process::id(), crate::cartridge::now_ms()));
    std::fs::create_dir_all(&dir)?;
    let mut tasks = vec![];
    for s in services {
        let p = sock(&dir, s.port);
        let _ = std::fs::remove_file(&p);
        let l = tokio::net::UnixListener::bind(&p)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o666));
        }
        let port = s.port;
        tasks.push(tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut u) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                        let _ = tokio::io::copy_bidirectional(&mut c, &mut u).await;
                    }
                });
            }
        }));
    }
    Ok(Some(Guard { dir, tasks }))
}

pub fn sock(dir: &Path, port: u16) -> PathBuf {
    dir.join(format!("{port}.sock"))
}

/// The relay started inside the box (node or python3, whichever it has):
/// 127.0.0.1:$SB_PORT -> /run/sb-host/$SB_PORT.sock.
pub const IN_BOX_RELAY: &str = r#"if command -v node >/dev/null 2>&1; then exec node -e "const n=require('net'),P=+process.env.SB_PORT;n.createServer(c=>{const s=n.connect('/run/sb-host/'+P+'.sock');c.pipe(s);s.pipe(c);s.on('error',()=>c.destroy());c.on('error',()=>s.destroy())}).listen(P,'127.0.0.1')"; elif command -v python3 >/dev/null 2>&1; then exec python3 -c "
import os,socket,threading
P=int(os.environ['SB_PORT'])
def pipe(a,b):
    try:
        while True:
            d=a.recv(65536)
            if not d: break
            b.sendall(d)
    except OSError: pass
    finally:
        a.close(); b.close()
l=socket.socket(); l.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); l.bind(('127.0.0.1',P)); l.listen(64)
while True:
    c,_=l.accept(); u=socket.socket(socket.AF_UNIX); u.connect('/run/sb-host/%d.sock'%P)
    threading.Thread(target=pipe,args=(c,u),daemon=True).start(); threading.Thread(target=pipe,args=(u,c),daemon=True).start()
"; else echo 'no node or python3 in the box for the host-service relay' >&2; exit 1; fi"#;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn the_host_relay_reaches_only_the_declared_port() {
        let svc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = svc.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut c, _) = svc.accept().await.unwrap();
            c.write_all(b"OKAY").await.unwrap();
        });
        let g = start("t", &[HostService { name: "svc".into(), port, reach: None }]).unwrap().unwrap();
        let mut u = tokio::net::UnixStream::connect(sock(&g.dir, port)).await.unwrap();
        let mut b = [0u8; 4];
        u.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"OKAY");
        assert_eq!(std::fs::read_dir(&g.dir).unwrap().count(), 1, "one socket per declared service, nothing else");
        let dir = g.dir.clone();
        drop(g);
        assert!(!dir.exists(), "the relay goes with its job");
        assert!(start("t", &[]).unwrap().is_none());
    }
}
