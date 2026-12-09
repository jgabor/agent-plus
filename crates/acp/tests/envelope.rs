//! The envelope of a JSON-RPC 2.0 message, which `read` and the guest's MCP
//! server both read: what JSON-RPC itself says, and nothing of a method's.

use acp::{Envelope, Error, Id, Refusal};
use extensions::json::parse;

fn read(text: &str) -> Result<Envelope, Refusal> {
    Envelope::read(parse(text).unwrap())
}

/// A method that ACP doesn't have is read, and its params are kept as they
/// came, a member named twice in them too, for the protocol to read.
#[test]
fn the_envelope_keeps_a_method_s_params_for_the_protocol() {
    assert_eq!(
        read(r#"{"jsonrpc":"2.0","id":"r","method":"tools/call","params":{"a":1,"a":2}}"#),
        Ok(Envelope::Request {
            id: Id::String("r".to_string()),
            method: "tools/call".to_string(),
            params: parse(r#"{"a":1,"a":2}"#),
        })
    );
    assert_eq!(
        read(r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":null}"#),
        Ok(Envelope::Notification {
            method: "notifications/initialized".to_string(),
            params: None,
        })
    );
    assert_eq!(
        read(r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"m"}}"#),
        Ok(Envelope::Response {
            id: Id::Null,
            result: Err(Error {
                code: Error::INVALID_REQUEST,
                message: "m".to_string(),
                data: None,
            }),
        })
    );
}

#[test]
fn the_envelope_refuses_a_member_named_twice_in_its_own_object() {
    for message in [
        r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","method":"ping","id":1,"id":1}"#,
    ] {
        assert_eq!(
            read(message),
            Err(Refusal::Repeated("id".to_string())),
            "{message}"
        );
    }
    assert_eq!(read("[]"), Err(Refusal::NotMessage));
}

/// An ID displays as a message carries it, so a reply can name it.
#[test]
fn an_id_displays_as_json() {
    assert_eq!(Id::Null.to_string(), "null");
    assert_eq!(Id::Number(-7).to_string(), "-7");
    assert_eq!(
        Id::String("a\"\n".to_string()).to_string(),
        r#""a\"\u000a""#
    );
}
