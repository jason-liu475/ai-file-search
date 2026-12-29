use std::io;

use ai_file_search_protocol::{Request, Response};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinSet;

use super::{ManagedSession, ServiceState, bounded_io, invalid_request};

pub(super) const MAX_CONNECTIONS: usize = 32;

pub(super) trait Listener {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn accept(&mut self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

#[cfg(windows)]
pub(super) struct PipeListener {
    endpoint: String,
    pending: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
impl PipeListener {
    pub fn bind(endpoint: &str) -> io::Result<Self> {
        let endpoint = super::pipe_name(endpoint);
        let pending = ai_file_search_platform::create_private_pipe(&endpoint, true)?;
        Ok(Self { endpoint, pending })
    }
}

#[cfg(windows)]
impl Listener for PipeListener {
    type Stream = tokio::net::windows::named_pipe::NamedPipeServer;

    async fn accept(&mut self) -> io::Result<Self::Stream> {
        loop {
            match self.pending.connect().await {
                Ok(()) => {
                    // Keep the namespace owned even when every client is busy.
                    let next = ai_file_search_platform::create_private_pipe(&self.endpoint, false)?;
                    return Ok(std::mem::replace(&mut self.pending, next));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                    ) || matches!(error.raw_os_error(), Some(232 | 233)) =>
                {
                    let _ = self.pending.disconnect();
                }
                Err(error) => return Err(error),
            }
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(unix)]
impl Listener for tokio::net::UnixListener {
    type Stream = tokio::net::UnixStream;

    async fn accept(&mut self) -> io::Result<Self::Stream> {
        super::accept_with_retry(|| tokio::net::UnixListener::accept(self))
            .await
            .map(|(stream, _)| stream)
    }
}

struct Connections<S> {
    reading: JoinSet<io::Result<(S, String)>>,
    writing: JoinSet<()>,
    waiting: Option<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connections<S> {
    fn has_capacity(&self) -> bool {
        self.reading.len() + self.writing.len() + usize::from(self.waiting.is_some())
            < MAX_CONNECTIONS
    }

    fn read(&mut self, mut stream: S) {
        self.reading.spawn(async move {
            let line = bounded_io::read_request(&mut stream).await?;
            Ok((stream, line))
        });
    }

    fn reply(&mut self, mut stream: S, response: Response) {
        self.writing.spawn(async move {
            let _ = bounded_io::write_response(&mut stream, &response.to_json_line()).await;
        });
    }

    fn finish_scan(&mut self, response: Option<Response>) {
        if let Some(response) = response {
            let stream = self.waiting.take().expect("manual scan has a client");
            self.reply(stream, response);
        }
    }

    async fn run(
        &mut self,
        identity: &ServiceState,
        session: &mut ManagedSession,
        listener: &mut impl Listener<Stream = S>,
    ) -> io::Result<()> {
        loop {
            // Keep the same pending pipe/accept across all timer and client wakes.
            let connection = listener.accept();
            tokio::pin!(connection);
            loop {
                tokio::select! {
                    biased;
                    result = session.background() => self.finish_scan(result?),
                    _ = self.writing.join_next(), if !self.writing.is_empty() => {}
                    read = self.reading.join_next(), if !self.reading.is_empty() => {
                        let Some(Ok(Ok((stream, line)))) = read else {
                            continue;
                        };
                        let outcome = match Request::from_json_line(&line) {
                            Ok(request) => session.request(identity, request),
                            Err(error) => Some(invalid_request(&error)),
                        };
                        if let Some(outcome) = outcome {
                            self.reply(stream, outcome.response);
                            if outcome.shutdown_requested {
                                return Ok(());
                            }
                        } else {
                            debug_assert!(self.waiting.is_none());
                            self.waiting = Some(stream);
                        }
                    }
                    accepted = &mut connection, if self.has_capacity() => {
                        self.read(accepted?);
                        break;
                    }
                }
            }
        }
    }
}

pub(super) async fn serve(
    identity: &ServiceState,
    mut session: ManagedSession,
    listener: &mut impl Listener,
) -> io::Result<()> {
    let mut clients = Connections {
        reading: JoinSet::new(),
        writing: JoinSet::new(),
        waiting: None,
    };
    let result = clients.run(identity, &mut session, listener).await;
    // Stop accepting work even if the shutdown reply cannot be delivered.
    // Drain on listener errors too, and honor the original manual scan reply.
    clients.reading.shutdown().await;
    clients.finish_scan(session.drain().await?);
    while clients.writing.join_next().await.is_some() {}
    result
}
