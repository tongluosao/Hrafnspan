//! Inspect routing metadata without printing the invitation's pairing secret.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected offline code file")?;
    let code = hrafnspan_linkcode::offline::Exchange::read_file(std::path::Path::new(&path), 0)?;
    println!(
        "{}",
        serde_json::json!({
            "kind": format!("{:?}", code.kind()), "expires": code.expires(),
            "expired": code.expires() <= hrafnspan_proto::linkcode::now_unix(),
            "candidates": code.candidates(), "hasPair": code.pair().is_some(),
            "fingerprint": hrafnspan_linkcode::fingerprint_hex(&hrafnspan_linkcode::fingerprint_of(code.public_key())),
        })
    );
    Ok(())
}
