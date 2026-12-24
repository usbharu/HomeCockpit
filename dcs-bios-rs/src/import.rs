use std::{io::Write, string::String};

use crate::error::Error;

pub trait CommandSink {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error>;
}

impl<T: Write> CommandSink for T {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        Write::write_all(self, bytes).map_err(Error::from)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportCommand<'a> {
    identifier: &'a str,
    argument: &'a str,
}

impl<'a> ImportCommand<'a> {
    pub fn new(identifier: &'a str, argument: &'a str) -> Result<Self, Error> {
        validate_identifier(identifier)?;
        validate_argument(argument)?;

        Ok(Self {
            identifier,
            argument,
        })
    }

    pub fn identifier(&self) -> &'a str {
        self.identifier
    }

    pub fn argument(&self) -> &'a str {
        self.argument
    }

    pub fn encoded_len(&self) -> usize {
        self.identifier.len() + 1 + self.argument.len() + 1
    }

    pub fn encode(&self) -> String {
        let mut buffer = String::with_capacity(self.encoded_len());
        buffer.push_str(self.identifier);
        buffer.push(' ');
        buffer.push_str(self.argument);
        buffer.push('\n');
        buffer
    }

    pub fn send<S: CommandSink>(&self, sink: &mut S) -> Result<(), Error> {
        let encoded = self.encode();
        sink.write_all(encoded.as_bytes())
    }
}

fn validate_identifier(identifier: &str) -> Result<(), Error> {
    if identifier.is_empty()
        || identifier
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || ch.is_ascii_control())
    {
        return Err(Error::CommandError());
    }

    Ok(())
}

fn validate_argument(argument: &str) -> Result<(), Error> {
    if argument.chars().any(|ch| ch.is_ascii_control()) {
        return Err(Error::CommandError());
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::vec::Vec;

    struct RecordingSink {
        writes: usize,
        bytes: Vec<u8>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                writes: 0,
                bytes: Vec::new(),
            }
        }
    }

    impl CommandSink for RecordingSink {
        fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(())
        }
    }

    #[test]
    fn import_command_encodes_as_plain_text_line() {
        let command = ImportCommand::new("UFC_COMM1_CHANNEL_SELECT", "3").unwrap();

        let encoded = command.encode();

        assert_eq!(encoded, "UFC_COMM1_CHANNEL_SELECT 3\n");
    }

    #[test]
    fn import_command_allows_arguments_with_spaces() {
        let command = ImportCommand::new("IFF_MODE", "AUDIO 1").unwrap();

        let encoded = command.encode();

        assert_eq!(encoded, "IFF_MODE AUDIO 1\n");
    }

    #[test]
    fn import_command_rejects_identifiers_with_whitespace() {
        assert!(ImportCommand::new("BAD IDENT", "1").is_err());
    }

    #[test]
    fn import_command_rejects_arguments_with_newlines() {
        assert!(ImportCommand::new("IDENT", "1\n2").is_err());
    }

    #[test]
    fn import_command_rejects_ascii_control_characters_including_nul() {
        assert!(ImportCommand::new("IDENT\0", "1").is_err());
        assert!(ImportCommand::new("IDENT\x01", "1").is_err());
        assert!(ImportCommand::new("IDENT", "1\0").is_err());
        assert!(ImportCommand::new("IDENT", "1\x1f").is_err());
        assert!(ImportCommand::new("IDENT", "1\x7f").is_err());
    }

    #[test]
    fn import_command_can_be_sent_to_a_sink() {
        let command = ImportCommand::new("MASTER_ARM_SW", "1").unwrap();
        let mut sink = Vec::new();

        command.send(&mut sink).unwrap();

        assert_eq!(sink, b"MASTER_ARM_SW 1\n");
    }

    #[test]
    fn import_command_sends_a_single_write_all() {
        let command = ImportCommand::new("UFC_COMM1_CHANNEL_SELECT", "3").unwrap();
        let mut sink = RecordingSink::new();

        command.send(&mut sink).unwrap();

        assert_eq!(sink.writes, 1);
        assert_eq!(sink.bytes, command.encode().as_bytes());
        assert_eq!(sink.bytes, b"UFC_COMM1_CHANNEL_SELECT 3\n");
    }
}
