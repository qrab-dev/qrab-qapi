//! Bounded mock sessions for tests, using the same JSON framing as the
//! clients. Enabled by the `mock` feature; add it to the dev-dependency:
//!
//! ```toml
//! [dev-dependencies.qapi-protocol]
//! package = "qrab-qapi-protocol"
//! version = "0.2"
//! features = ["mock"]
//! ```
use crate::{
    Error, ProtocolViolation, Result, engine,
    framing::{self, JsonReader},
};
use qapi_core::QapiCommand;
use serde::Serialize;
use serde_json::{Value, json};
use std::any::TypeId;
use tokio::{
    io::AsyncWriteExt,
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};

/// A command a mock session received.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ParsedCommand {
    pub name: String,
    pub arguments: Value,
    pub oob: bool,
    pub id: Option<Value>,
}

/// A request, without its ID, has the verb, a nonempty command name and
/// at most object arguments.
fn validate(value: &Value, oob: bool) -> Result<()> {
    let verb = if oob { "exec-oob" } else { "execute" };
    let object = value
        .as_object()
        .ok_or(Error::Protocol(ProtocolViolation::NotAnObject(None)))?;
    if !object.get(verb).and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        || object.keys().any(|k| k != verb && k != "arguments")
        || object.get("arguments").is_some_and(|v| !v.is_object())
    {
        return Err(Error::Protocol(ProtocolViolation::InvalidCommand {
            verb,
        }));
    }
    Ok(())
}

/// Refuse any other command than an in-band `expected`.
fn expect(command: &ParsedCommand, expected: &'static str) -> Result<()> {
    if command.name != expected || command.oob {
        return Err(Error::Protocol(ProtocolViolation::UnexpectedCommand {
            expected,
            found: command.name.clone(),
            oob: command.oob,
        }));
    }
    Ok(())
}

/// Refuse a typed reply for anything but the command just read.
fn expect_typed<C: QapiCommand>(last: Option<&ParsedCommand>) -> Result<()> {
    match last {
        Some(command) if command.name == C::NAME => Ok(()),
        other => Err(Error::Protocol(ProtocolViolation::UnexpectedCommand {
            expected: C::NAME,
            found: other.map(|c| c.name.clone()).unwrap_or_default(),
            oob: other.is_some_and(|c| c.oob),
        })),
    }
}

/// The largest message a mock session reads or writes.
const LIMIT: usize = 64 * 1024 * 1024 + 1024;

/// The reading half of a [`QmpSession`], from [`QmpSession::split`], for a
/// mock that reads commands in one task and writes in another.
pub struct QmpReader {
    reader: JsonReader<OwnedReadHalf>,
    // Whether the client enabled OOB; `exec-oob` is refused until it has.
    oob: bool,
    // The last command read, which the typed reply is checked against.
    last: Option<ParsedCommand>,
}

impl std::fmt::Debug for QmpReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QmpReader")
            .field("oob", &self.oob)
            .finish_non_exhaustive()
    }
}

/// The writing half of a [`QmpSession`], from [`QmpSession::split`].
#[derive(Debug)]
pub struct QmpWriter {
    writer: OwnedWriteHalf,
    // The release this mock advertised. Held here, not on the session, so
    // that the half from `QmpSession::split` can serialize a typed reply.
    version: Option<(u32, u32, u32)>,
}

impl QmpReader {
    pub async fn recv_command_full(&mut self) -> Result<ParsedCommand> {
        let command = self.read_command().await?;
        self.last = Some(command.clone());
        Ok(command)
    }
    async fn read_command(&mut self) -> Result<ParsedCommand> {
        let bytes = self.reader.next().await?;
        let mut value: Value =
            serde_json::from_slice(&bytes).map_err(Error::Malformed)?;
        let id = value.as_object_mut().and_then(|o| o.remove("id"));
        let oob = value.get("exec-oob").is_some();
        validate(&value, oob)?;
        if oob && !self.oob {
            return Err(Error::Protocol(ProtocolViolation::OobNotEnabled));
        }
        let verb = if oob { "exec-oob" } else { "execute" };
        Ok(ParsedCommand {
            name: value[verb].as_str().unwrap().to_owned(),
            arguments: value
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({})),
            oob,
            id,
        })
    }
}

impl QmpWriter {
    /// Records the release this mock speaks, which the typed replies
    /// serialize for. [`QmpSession::send_greeting`] sets it; a guest agent,
    /// which advertises its version in its own `guest-info` reply rather
    /// than in a greeting, sets it through [`QgaSession::set_version`].
    pub fn set_version(&mut self, major: u32, minor: u32, micro: u32) {
        self.version = Some((major, minor, micro));
    }
    /// The reply body for `C`'s own [`Returns`](QapiCommand::Returns),
    /// serialized for the recorded release.
    fn reply_body<C: QapiCommand>(&self, returns: &C::Returns) -> Result<Value>
    where
        C::Returns: Serialize,
    {
        let version = self
            .version
            .ok_or(Error::Protocol(ProtocolViolation::MissingGreeting))?;
        // `with_version` must not wrap an await, so encode before sending.
        let value =
            qapi_core::to_value(version, returns).map_err(Error::Encode)?;
        // A command that returns nothing has `()` for its Returns, which
        // serde writes as `null`. QEMU answers such a command with `{}`, so
        // send that: a fixture must not state a reply QEMU never sends.
        // Only `()` is answered that way, by its type and not by the value
        // it encoded to, so a return type whose own null is a value keeps
        // it rather than being reshaped into an object QEMU never sends.
        Ok(if TypeId::of::<C::Returns>() == TypeId::of::<()>() {
            json!({})
        } else {
            value
        })
    }
    /// Replies with `C`'s own [`Returns`](QapiCommand::Returns) under an
    /// explicit response id, for a mock that reads several commands before
    /// answering, or answers them out of order.
    ///
    /// This half never saw the command, so it cannot check the reply against
    /// it; [`QmpSession::send_reply`] does.
    pub async fn send_reply_with_id<C: QapiCommand>(
        &mut self,
        returns: &C::Returns,
        id: Option<Value>,
    ) -> Result<()>
    where
        C::Returns: Serialize,
    {
        let value = self.reply_body::<C>(returns)?;
        self.send_return_with_id(value, id).await
    }
    async fn send(&mut self, value: Value) -> Result<()> {
        framing::write_json(&mut self.writer, &value, LIMIT).await
    }
    pub async fn send_return_with_id(
        &mut self,
        value: Value,
        id: Option<Value>,
    ) -> Result<()> {
        let mut reply = json!({"return": value});
        if let Some(id) = id {
            reply["id"] = id;
        }
        self.send(reply).await
    }
    async fn send_error_with_id(
        &mut self,
        class: &str,
        desc: &str,
        id: Option<Value>,
    ) -> Result<()> {
        let mut reply = json!({"error": {"class": class, "desc": desc}});
        if let Some(id) = id {
            reply["id"] = id;
        }
        self.send(reply).await
    }
    pub async fn send_event(&mut self, name: &str, data: Value) -> Result<()> {
        self.send(
            json!({"event": name, "data": data, "timestamp": {"seconds": 0, "microseconds": 0}}),
        )
        .await
    }
}

/// A mock QMP server on one connection.
///
/// [`negotiate`](Self::negotiate) also answers the `query-commands` that a
/// client sends right after `qmp_capabilities`
/// ([`ClientOptions::probe_commands`](crate::ClientOptions::probe_commands)),
/// so later reads see only the commands of the test. By default it answers
/// with a `CommandNotFound` error, which leaves the client checking calls
/// against the release alone; [`offer_commands`](Self::offer_commands)
/// answers with a list instead.
#[derive(Debug)]
pub struct QmpSession {
    reader: QmpReader,
    writer: QmpWriter,
    last_id: Option<Value>,
    offered: Option<Vec<String>>,
    expect_probe: bool,
    probes: usize,
    // The first command after negotiation, when it was not the probe.
    pending: Option<ParsedCommand>,
}

impl QmpSession {
    pub async fn accept(listener: &UnixListener) -> Result<Self> {
        Ok(Self::from_stream(listener.accept().await?.0))
    }
    pub fn from_stream(stream: UnixStream) -> Self {
        let (read, write) = stream.into_split();
        Self {
            reader: QmpReader {
                reader: JsonReader::new(read, LIMIT),
                oob: false,
                last: None,
            },
            writer: QmpWriter { writer: write, version: None },
            last_id: None,
            offered: None,
            expect_probe: true,
            probes: 0,
            pending: None,
        }
    }
    /// Split the session into halves. The halves answer nothing on their
    /// own: split after [`negotiate`](Self::negotiate), which answers the
    /// client's `query-commands`.
    pub fn split(self) -> (QmpReader, QmpWriter) {
        (self.reader, self.writer)
    }
    /// Answer the client's `query-commands` with these command names.
    pub fn offer_commands<I, S>(&mut self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.offered = Some(names.into_iter().map(Into::into).collect());
    }
    /// Whether [`negotiate`](Self::negotiate) waits for the client's
    /// `query-commands`, as by default. Turn it off for a client whose
    /// options turn the query off, when the test awaits the handshake
    /// before the client sends a command.
    pub fn expect_probe(&mut self, expect: bool) {
        self.expect_probe = expect;
    }
    /// How many `query-commands` probes the session answered.
    pub fn probes(&self) -> usize {
        self.probes
    }
    pub async fn send_greeting(
        &mut self,
        major: u32,
        minor: u32,
        micro: u32,
    ) -> Result<()> {
        self.writer.set_version(major, minor, micro);
        self.writer.send(json!({"QMP": {"version": {"qemu": {"major": major, "minor": minor, "micro": micro}, "package": ""}, "capabilities": ["oob"]}})).await
    }
    /// Answer `qmp_capabilities`, then the client's `query-commands`. The
    /// greeting advertises OOB, which the client may enable; later
    /// `exec-oob` commands are refused unless it did. A first command that
    /// is not the probe, from a client that does not send it, is kept for
    /// the next read.
    pub async fn negotiate(&mut self) -> Result<()> {
        let command = self.recv_command_full().await?;
        expect(&command, "qmp_capabilities")?;
        match command.arguments.get("enable") {
            None => {}
            Some(enable) if enable == &json!(["oob"]) => self.reader.oob = true,
            Some(_) => {
                return Err(Error::Protocol(
                    ProtocolViolation::UnsupportedCapabilities,
                ));
            }
        }
        self.send_return(json!({})).await?;
        if !self.expect_probe {
            return Ok(());
        }
        let next = self.reader.recv_command_full().await?;
        // The client sends its probe with the handshake's ID 0; its later
        // requests, a query-commands of its own included, count from 1.
        if next.name != "query-commands"
            || next.oob
            || next.id != Some(json!(0))
        {
            self.pending = Some(next);
            return Ok(());
        }
        self.probes += 1;
        match &self.offered {
            Some(names) => {
                let names: Vec<Value> =
                    names.iter().map(|name| json!({"name": name})).collect();
                self.writer
                    .send_return_with_id(Value::Array(names), next.id)
                    .await
            }
            None => {
                self.writer
                    .send_error_with_id(
                        "CommandNotFound",
                        "The command query-commands has not been found",
                        next.id,
                    )
                    .await
            }
        }
    }
    pub async fn recv_command(&mut self) -> Result<(String, Value)> {
        let command = self.recv_command_full().await?;
        Ok((command.name, command.arguments))
    }
    pub async fn recv_command_full(&mut self) -> Result<ParsedCommand> {
        let command = match self.pending.take() {
            Some(command) => command,
            None => self.reader.recv_command_full().await?,
        };
        self.last_id = command.id.clone();
        self.reader.last = Some(command.clone());
        Ok(command)
    }
    /// Replies to the most recently received command. For pipelined mocks,
    /// preserve each ParsedCommand.id and use send_return_with_id instead.
    pub async fn send_return(&mut self, value: Value) -> Result<()> {
        self.writer.send_return_with_id(value, self.last_id.clone()).await
    }
    /// Replies to the last received command with that command's own
    /// [`Returns`](QapiCommand::Returns) type, serialized for the release
    /// this mock advertised in [`send_greeting`](Self::send_greeting). The
    /// fixture therefore states the reply as values, and the wire layout
    /// follows the advertised release: the same value emits each release's
    /// field names, so a schema change reaches the fixture as a compile
    /// error rather than as a reply that silently stops decoding.
    ///
    /// A command that returns nothing is answered with `{}`, as QEMU
    /// answers it, not with the `null` a bare serde unit would give.
    ///
    /// Answering a command other than `C` is a test bug, so it fails with
    /// [`ProtocolViolation::UnexpectedCommand`] instead of sending. An
    /// out-of-band command may be answered: the client awaits its reply
    /// like any other.
    ///
    /// Prefer [`send_return`](Self::send_return) with a hand-written
    /// [`Value`] when the wire bytes are themselves what the test asserts,
    /// such as a field whose name differs across releases: building that
    /// reply from the generated types would encode and decode through the
    /// same definition and prove nothing.
    pub async fn send_reply<C: QapiCommand>(
        &mut self,
        returns: &C::Returns,
    ) -> Result<()>
    where
        C::Returns: Serialize,
    {
        expect_typed::<C>(self.reader.last.as_ref())?;
        let id = self.last_id.clone();
        self.writer.send_reply_with_id::<C>(returns, id).await
    }
    /// [`send_reply`](Self::send_reply) under an explicit response id, for a
    /// mock that reads several commands before answering, or answers them
    /// out of order. The id comes from the `ParsedCommand` being answered,
    /// which is not necessarily the last one read, so the reply is not
    /// checked against it.
    pub async fn send_reply_with_id<C: QapiCommand>(
        &mut self,
        returns: &C::Returns,
        id: Option<Value>,
    ) -> Result<()>
    where
        C::Returns: Serialize,
    {
        self.writer.send_reply_with_id::<C>(returns, id).await
    }
    pub async fn send_return_with_id(
        &mut self,
        value: Value,
        id: Option<Value>,
    ) -> Result<()> {
        self.writer.send_return_with_id(value, id).await
    }
    pub async fn send_error(&mut self, class: &str, desc: &str) -> Result<()> {
        self.writer.send_error_with_id(class, desc, self.last_id.clone()).await
    }
    pub async fn send_event(&mut self, name: &str, data: Value) -> Result<()> {
        self.writer.send_event(name, data).await
    }
}

/// A mock guest agent on one connection.
#[derive(Debug)]
pub struct QgaSession {
    reader: QmpReader,
    writer: QmpWriter,
}
impl QgaSession {
    pub async fn accept(listener: &UnixListener) -> Result<Self> {
        Ok(Self::from_stream(listener.accept().await?.0))
    }
    pub fn from_stream(stream: UnixStream) -> Self {
        let session = QmpSession::from_stream(stream);
        Self { reader: session.reader, writer: session.writer }
    }
    pub async fn handle_sync(&mut self) -> Result<i64> {
        self.reader.reader.reset_at_sentinel().await?;
        let command = self.reader.recv_command_full().await?;
        expect(&command, "guest-sync-delimited")?;
        let nonce = command.arguments["id"]
            .as_i64()
            .ok_or(Error::Protocol(ProtocolViolation::MissingSyncNonce))?;
        let mut bytes = vec![0xff];
        bytes.extend(engine::encode(&json!({"return": nonce}), LIMIT)?);
        self.writer.writer.write_all(&bytes).await?;
        Ok(nonce)
    }
    pub async fn recv_command(&mut self) -> Result<(String, Value)> {
        let command = self.reader.recv_command_full().await?;
        if command.oob {
            return Err(Error::Protocol(ProtocolViolation::GuestAgentOob));
        }
        Ok((command.name, command.arguments))
    }
    pub async fn send_return(&mut self, value: Value) -> Result<()> {
        self.writer.send_return_with_id(value, None).await
    }
    /// Records the release this agent reports. A guest agent advertises its
    /// version in its own `guest-info` reply rather than in a greeting, so
    /// set it to the version that reply carries; [`send_reply`](Self::send_reply)
    /// serializes for it.
    pub fn set_version(&mut self, major: u32, minor: u32, micro: u32) {
        self.writer.set_version(major, minor, micro);
    }
    /// Replies to the last received command with that command's own
    /// [`Returns`](QapiCommand::Returns), as
    /// [`QmpSession::send_reply`] does. A guest agent's replies carry no
    /// id, and it never answers an out-of-band command.
    pub async fn send_reply<C: QapiCommand>(
        &mut self,
        returns: &C::Returns,
    ) -> Result<()>
    where
        C::Returns: Serialize,
    {
        expect_typed::<C>(self.reader.last.as_ref())?;
        self.writer.send_reply_with_id::<C>(returns, None).await
    }
    pub async fn send_error(&mut self, class: &str, desc: &str) -> Result<()> {
        self.writer.send_error_with_id(class, desc, None).await
    }
}
