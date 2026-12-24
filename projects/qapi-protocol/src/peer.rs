//! What the handshake learned about the peer, and the part of every call
//! that depends on it: which commands the peer runs, and the version scope
//! in which a request is encoded and its reply decoded.
use crate::{
    Error, InvalidRequestKind, MissingCommand, PeerCommands, Required, Result,
    Unavailability, wire,
};
use qapi_core::{EncodeError, QapiCommand};
use serde::de::DeserializeOwned;
use serde_json::{Value, value::RawValue};

/// The peer's release, and its commands if it listed them.
pub(crate) struct Peer {
    pub version: (u32, u32, u32),
    pub commands: Option<PeerCommands>,
}

impl Peer {
    /// Why the peer cannot run `command`, if it cannot: its release first,
    /// then its list.
    pub fn refusal(&self, command: &Required) -> Option<Unavailability> {
        if self.version < command.since
            || command.removed.is_some_and(|removed| self.version >= removed)
        {
            return Some(Unavailability::Release);
        }
        self.unlisted(command.name)
    }

    /// Why the peer's list refuses the command `name`, if it does. Without
    /// a list, any name goes to the peer.
    fn unlisted(&self, name: &str) -> Option<Unavailability> {
        let commands = self.commands.as_ref()?;
        if commands.offers(name) {
            None
        } else if commands.is_disabled(name) {
            Some(Unavailability::Disabled)
        } else {
            Some(Unavailability::NotOffered)
        }
    }

    fn unavailable(&self, name: &str, reason: Unavailability) -> Error {
        Error::Unavailable { name: name.into(), version: self.version, reason }
    }

    /// Check every command of `required`, and list all those that the peer
    /// cannot run.
    pub fn require(&self, required: &[Required]) -> Result<()> {
        let missing: Vec<MissingCommand> = required
            .iter()
            .filter_map(|command| {
                let reason = self.refusal(command)?;
                Some(MissingCommand { name: command.name.into(), reason })
            })
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(Error::MissingCommands { version: self.version, missing })
        }
    }

    /// The request of a typed command that a call waits for, out of band
    /// with `oob`. A command that sends no success response is refused: the
    /// call would wait for one until its deadline.
    pub fn command<C: QapiCommand>(&self, cmd: &C, oob: bool) -> Result<Value> {
        if oob && !C::allows_oob(self.version) {
            return Err(Error::InvalidRequest(
                InvalidRequestKind::OobNotAllowed { command: C::NAME.into() },
            ));
        }
        if !C::sends_success_response(self.version) {
            return Err(Error::InvalidRequest(
                InvalidRequestKind::NoSuccessResponse {
                    command: C::NAME.into(),
                },
            ));
        }
        self.encode(cmd, oob)
    }

    /// The request of a typed command that must send no success response.
    pub fn command_without_reply<C: QapiCommand>(
        &self,
        cmd: &C,
    ) -> Result<Value> {
        if C::sends_success_response(self.version) {
            return Err(Error::InvalidRequest(
                InvalidRequestKind::HasResponse { command: C::NAME.into() },
            ));
        }
        self.encode(cmd, false)
    }

    /// Serialize a typed command for the peer. A command that the peer
    /// cannot run, or a type, variant or field it uses that is outside the
    /// peer's release, is `Unavailable`.
    fn encode<C: QapiCommand>(&self, cmd: &C, oob: bool) -> Result<Value> {
        if let Some(reason) = self.refusal(&Required::of::<C>()) {
            return Err(self.unavailable(C::NAME, reason));
        }
        match qapi_core::to_value(self.version, cmd) {
            Ok(args) => wire::request(C::NAME, args, oob),
            Err(EncodeError::Unavailable { name, version }) => {
                let reason = Unavailability::Release;
                Err(Error::Unavailable { name, version, reason })
            }
            Err(error) => Err(Error::Encode(error)),
        }
    }

    /// The request of the raw command `name`, of which only the peer's list
    /// says whether the peer runs it.
    pub fn raw(&self, name: &str, args: Value, oob: bool) -> Result<Value> {
        let request = wire::request(name, args, oob)?;
        match self.unlisted(name) {
            Some(reason) => Err(self.unavailable(name, reason)),
            None => Ok(request),
        }
    }

    /// Decode a reply in the peer's version scope.
    pub fn decode<T: DeserializeOwned + 'static>(
        &self,
        reply: &RawValue,
    ) -> Result<T> {
        qapi_core::with_version(self.version, || wire::decode(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_there_from_its_first_release_until_the_one_without_it() {
        let command = Required {
            name: "x-command",
            since: (9, 1, 0),
            removed: Some((10, 0, 0)),
        };
        for (version, runs) in [
            ((9, 0, 99), false),
            ((9, 1, 0), true),
            ((9, 2, 4), true),
            ((10, 0, 0), false),
            ((11, 1, 3), false),
        ] {
            let peer = Peer { version, commands: None };
            let refusal = peer.refusal(&command);
            assert_eq!(refusal.is_none(), runs, "{version:?}: {refusal:?}");
        }
    }
}
