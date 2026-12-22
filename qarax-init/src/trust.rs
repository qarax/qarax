//! The CA of a VM with secrets. Its host's gateway answers for the secrets'
//! hosts with certificates that this CA signs, so the guest's programs must
//! trust it. They read their CAs from a bundle, a file whose place is the
//! distribution's choice, or a variable's.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The bundles of distributions, Debian's and Alpine's first, which is made in
/// an image that has none.
const BUNDLES: [&str; 5] = [
    "etc/ssl/certs/ca-certificates.crt",
    "etc/pki/tls/certs/ca-bundle.crt",
    "etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "etc/ssl/ca-bundle.pem",
    "etc/ssl/cert.pem",
];

/// Where distributions keep the CAs an administrator adds, for when they make
/// their bundle again.
const ADDED_CAS: [&str; 2] = [
    "usr/local/share/ca-certificates",
    "etc/pki/ca-trust/source/anchors",
];

/// What names a bundle to OpenSSL and Go, to Python's requests, and to Node.js,
/// the last two of which bring their own.
const VARIABLES: [&str; 3] = ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"];

/// Make the programs under `root` trust `ca`, a certificate in PEM: added to the
/// bundles they use, those the image's own `env` names included. Returns the
/// variables they need, and the problems.
pub(crate) fn trust(
    ca: &str,
    root: &Path,
    env: impl Fn(&str) -> Option<OsString>,
) -> (Vec<(&'static str, PathBuf)>, Vec<String>) {
    let mut bundles: Vec<PathBuf> = BUNDLES
        .iter()
        .map(|bundle| root.join(bundle))
        .filter(|bundle| bundle.is_file())
        .collect();
    if bundles.is_empty() {
        bundles.push(root.join(BUNDLES[0]));
    }
    let variables = VARIABLES.map(|variable| {
        let file = env(variable).map_or_else(|| bundles[0].clone(), PathBuf::from);
        (variable, file)
    });
    bundles.extend(variables.iter().map(|(_, file)| file.clone()));

    let added = ADDED_CAS
        .iter()
        .map(|dir| root.join(dir))
        .filter(|dir| dir.is_dir())
        .map(|dir| dir.join("qarax.crt"));
    let problems = bundles
        .into_iter()
        .chain(added)
        .filter_map(|file| {
            let error = add(&file, ca).err()?;
            Some(format!("adding the VM's CA to {}: {error}", file.display()))
        })
        .collect();
    (variables.to_vec(), problems)
}

/// Add `ca` to `bundle`, unless it is there: two of the bundles can be one
/// file, and one on a disk that outlives the boot has it from the last one.
fn add(bundle: &Path, ca: &str) -> std::io::Result<()> {
    let current = match std::fs::read(bundle) {
        Ok(current) => current,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = bundle.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    let ca = ca.trim();
    if current
        .windows(ca.len())
        .any(|window| window == ca.as_bytes())
    {
        return Ok(());
    }
    let newline = if current.is_empty() || current.ends_with(b"\n") {
        ""
    } else {
        "\n"
    };
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(bundle)?
        .write_all(format!("{newline}{ca}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processes::tests::tempdir::Dir;

    const CA: &str = "-----BEGIN CERTIFICATE-----\nqarax\n-----END CERTIFICATE-----\n";

    fn put(root: &Path, file: &str, contents: &str) -> PathBuf {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn the_ca_joins_the_images_bundle_once_however_often_it_boots() {
        let dir = Dir::new();
        let root = dir.path();
        // Fedora's: the bundle's name in /etc is a link to it.
        let bundle = put(root, "etc/pki/extracted/tls-ca-bundle.pem", "public CAs");
        let link = root.join("etc/pki/tls/certs/ca-bundle.crt");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&bundle, &link).unwrap();
        std::fs::create_dir_all(root.join("etc/pki/ca-trust/source/anchors")).unwrap();

        for _boot in 0..2 {
            let (variables, problems) = trust(CA, root, |_| None);
            assert_eq!(problems, Vec::<String>::new());
            assert_eq!(variables, VARIABLES.map(|name| (name, link.clone())));
            assert_eq!(read(&bundle), format!("public CAs\n{CA}"));
        }
        let anchor = root.join("etc/pki/ca-trust/source/anchors/qarax.crt");
        assert_eq!(read(&anchor), CA);
    }

    #[test]
    fn an_image_keeps_the_bundle_it_names() {
        let dir = Dir::new();
        let root = dir.path();
        let public = put(root, "etc/ssl/certs/ca-certificates.crt", "public CAs\n");
        let company = put(root, "opt/company.pem", "company CA\n");

        let (variables, _) = trust(CA, root, |name| {
            (name == "SSL_CERT_FILE").then(|| company.clone().into())
        });

        assert_eq!(
            variables,
            [
                ("SSL_CERT_FILE", company.clone()),
                ("REQUESTS_CA_BUNDLE", public.clone()),
                ("NODE_EXTRA_CA_CERTS", public.clone()),
            ]
        );
        assert_eq!(read(&company), format!("company CA\n{CA}"));
        assert_eq!(read(&public), format!("public CAs\n{CA}"));
    }

    #[test]
    fn an_image_without_a_bundle_gets_one() {
        let dir = Dir::new();
        let (variables, problems) = trust(CA, dir.path(), |_| None);
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(read(&variables[0].1), CA);
    }
}
