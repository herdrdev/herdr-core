//! Only an SSH bridge with destination opt-in may offer its own agent socket.

pub(super) fn forwarded_socket(paths: &crate::paths::Paths) -> Option<String> {
    let settings = crate::config::load(&paths.config).ok()?;
    if !settings.ssh_agent_forwarding || !crate::platform::SSH_LOGIN.iter().any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    std::env::var("SSH_AUTH_SOCK").ok().filter(|path| !path.is_empty() && std::path::Path::new(path).is_absolute())
}

#[cfg(test)]
mod tests {
    fn forwarded(mut source: &[u8], socket: Option<&str>) -> Vec<u8> {
        let mut output = Vec::new();
        super::super::forward(&mut source, &mut output, &Default::default(), socket);
        output
    }

    #[test]
    fn only_a_framed_hello_is_augmented_and_all_other_fields_survive() {
        let source = b"{\"jsonrpc\":\"2.0\",\"id\":\"caller\",\"method\":\"hello\",\"params\":{\"generation\":1,\"framed\":true,\"features\":[\"resize_notifications\"],\"core\":{\"id\":\"other\",\"name\":\"laptop\"},\"ssh_agent_socket\":\"/untrusted\"}}\nmore bytes";
        let output = forwarded(source, Some("/forwarded"));
        let mut lines = output.splitn(2, |b| *b == b'\n');
        let mut actual: serde_json::Value = serde_json::from_slice(lines.next().unwrap()).unwrap();
        assert_eq!(actual["params"]["ssh_agent_socket"], "/forwarded");
        actual["params"]["ssh_agent_socket"] = "/untrusted".into();
        let expected: serde_json::Value =
            serde_json::from_slice(source.split(|b| *b == b'\n').next().unwrap()).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(lines.next().unwrap(), b"more bytes");
    }

    #[test]
    fn a_bridge_without_its_own_agent_does_not_pass_on_a_callers_path() {
        let line = b"{\"method\":\"hello\",\"params\":{\"framed\":true,\"ssh_agent_socket\":\"/client\"}}\n";
        let output = forwarded(line, None);
        let request: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(request["params"], serde_json::json!({"framed": true}));
    }

    #[test]
    fn plain_invalid_and_overlong_prefixes_pass_through_without_losing_bytes() {
        for source in [
            b"{\"method\":\"hello\",\"params\":{}}\nnext\n".to_vec(),
            b"{\"method\":\"server.status\",\"params\":{}}\nnext\n".to_vec(),
            b"not json\nnext\n".to_vec(),
            [vec![b'x'; 70 * 1024], vec![b'\n']].concat(),
        ] {
            assert_eq!(forwarded(&source, Some("/forwarded")), source);
        }
    }
}
