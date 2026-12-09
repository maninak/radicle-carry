//! Probe P5: does `Profile::signer()` find a signer here (for example inside a systemd user
//! unit)? It makes the same call `git-remote-rad` makes, then signs a fixed message.
use radicle::crypto::signature::Signer as _;
use radicle::profile::Profile;

fn main() {
    let profile = match Profile::load() {
        Ok(p) => p,
        Err(e) => {
            println!("no profile: {e}");
            std::process::exit(2);
        }
    };
    println!(
        "nid {} encrypted {:?} RAD_PASSPHRASE {} SSH_AUTH_SOCK {}",
        profile.id(),
        profile.keystore.is_encrypted(),
        std::env::var_os("RAD_PASSPHRASE").is_some(),
        std::env::var_os("SSH_AUTH_SOCK").is_some(),
    );
    match profile.signer() {
        Ok(signer) => match signer.try_sign(b"rad-carry probe P5") {
            Ok(_) => println!("signer ok, signed"),
            Err(e) => {
                println!("signer found, signing failed: {e}");
                std::process::exit(1);
            }
        },
        Err(e) => {
            println!("no signer: {e}");
            std::process::exit(1);
        }
    }
}
