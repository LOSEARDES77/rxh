//! First run without a configuration file: `rxh run` with `--init-admin`
//! writes one that only serves the admin API, over HTTPS with a self-signed
//! certificate, so the first user is created and the servers are added from
//! the dashboard.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{self, Path};

/// Name of the certificate written next to the configuration file.
const CERT: &str = "admin-cert.pem";
/// Name of the private key written next to the configuration file.
const KEY: &str = "admin-key.pem";

/// Writes the configuration file `path` when it does not exist: the admin
/// API on `listen` over HTTPS, and no server. The certificate and its key
/// go next to `path`, and the ones already there are kept. Returns whether
/// the file was written; an existing file is never touched.
pub(crate) fn write_if_missing(path: &Path, listen: SocketAddr) -> Result<bool, String> {
    let failed = |path: &Path, err: io::Error| format!("{}: {err}", path.display());
    if path.try_exists().map_err(|err| failed(path, err))? {
        return Ok(false);
    }
    let path = path::absolute(path).map_err(|err| failed(path, err))?;
    let directory = path.parent().expect("an absolute file path has a parent");
    let cert = directory.join(CERT);
    let key = directory.join(KEY);
    if !(cert.exists() && key.exists()) {
        let generated = rcgen::generate_simple_self_signed(vec![String::from("localhost")])
            .map_err(|err| format!("cannot generate the admin certificate: {err}"))?;
        write_new(&cert, &generated.cert.pem(), 0o644).map_err(|err| failed(&cert, err))?;
        write_new(&key, &generated.signing_key.serialize_pem(), 0o600)
            .map_err(|err| failed(&key, err))?;
    }
    let quoted = |path: &Path| -> Result<toml_edit::Value, String> {
        let text = path
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
        Ok(toml_edit::Value::from(text))
    };
    let text = format!(
        "# Written by rxh on its first run. Create the first user and add the servers\n\
         # on the dashboard, https://<this machine>:{port}/dashboard, with the setup\n\
         # code of the log. The certificate is self-signed: replace it with your own.\n\
         [admin]\n\
         listen = \"{listen}\"\n\
         tls = {{ cert = {cert}, key = {key} }}\n",
        port = listen.port(),
        cert = quoted(&cert)?,
        key = quoted(&key)?,
    );
    write_new(&path, &text, 0o644).map_err(|err| failed(&path, err))?;
    Ok(true)
}

/// Creates `path` with `text` and the unix permissions `mode`, failing when
/// it exists.
fn write_new(path: &Path, text: &str, mode: u32) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxh_core::config::{AdminListen, Config};
    use std::fs;

    const LISTEN: &str = "0.0.0.0:81";

    #[test]
    fn writes_a_valid_configuration_with_only_the_admin_api_over_https() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rxh.toml");
        assert!(write_if_missing(&path, LISTEN.parse().unwrap()).unwrap());

        let config = Config::from_toml(&fs::read_to_string(&path).unwrap()).unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.admin.listen,
            AdminListen::Tcp(LISTEN.parse().unwrap())
        );
        assert!(config.admin.tls.is_some(), "0.0.0.0 without tls is refused");
        assert!(config.servers.is_empty());
        let key = fs::read_to_string(directory.path().join(KEY)).unwrap();
        assert!(key.contains("PRIVATE KEY"), "{key}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(directory.path().join(KEY))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "only the owner reads the key");
        }
    }

    #[test]
    fn an_existing_file_and_certificate_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rxh.toml");
        fs::write(&path, "# mine\n").unwrap();
        assert!(!write_if_missing(&path, LISTEN.parse().unwrap()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "# mine\n");
        assert!(!directory.path().join(CERT).exists());

        fs::remove_file(&path).unwrap();
        fs::write(directory.path().join(CERT), "cert").unwrap();
        fs::write(directory.path().join(KEY), "key").unwrap();
        assert!(write_if_missing(&path, LISTEN.parse().unwrap()).unwrap());
        assert_eq!(
            fs::read_to_string(directory.path().join(CERT)).unwrap(),
            "cert"
        );
        assert_eq!(
            fs::read_to_string(directory.path().join(KEY)).unwrap(),
            "key"
        );
    }

    #[test]
    fn a_directory_that_cannot_hold_the_file_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        fs::write(&file, "").unwrap();
        let err = write_if_missing(&file.join("rxh.toml"), LISTEN.parse().unwrap()).unwrap_err();
        assert!(err.contains("file"), "{err}");
    }
}
