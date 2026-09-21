//! TCP gate for a deterministic WS outage while the exchange HTTP API stays up.
use anyhow::Result;
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};

pub(super) struct WsOutage {
    pub url: String,
    commands: mpsc::Sender<(bool, oneshot::Sender<()>)>,
    task: JoinHandle<()>,
}

impl WsOutage {
    pub(super) async fn new(upstream: &str) -> Result<Self> {
        let upstream = upstream.trim_start_matches("ws://").to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}", listener.local_addr()?);
        let (commands, mut rx) = mpsc::channel::<(bool, oneshot::Sender<()>)>(4);
        let task = tokio::spawn(async move {
            let mut paused = false;
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    command = rx.recv() => {
                        let Some((pause, ack)) = command else { break; };
                        paused = pause;
                        if paused {
                            connections.abort_all();
                            while connections.join_next().await.is_some() {}
                        }
                        let _ = ack.send(());
                    }
                    accepted = listener.accept(), if !paused => {
                        let Ok((mut downstream, _)) = accepted else { break; };
                        let upstream = upstream.clone();
                        connections.spawn(async move {
                            if let Ok(mut upstream) = TcpStream::connect(upstream).await {
                                let _ = copy_bidirectional(&mut downstream, &mut upstream).await;
                            }
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Ok(Self {
            url,
            commands,
            task,
        })
    }

    pub(super) async fn set_paused(&self, paused: bool) -> Result<()> {
        let (ack, done) = oneshot::channel();
        self.commands.send((paused, ack)).await?;
        done.await?;
        Ok(())
    }
}

impl Drop for WsOutage {
    fn drop(&mut self) {
        self.task.abort();
    }
}
