use crate::browser;

/// The file hosts sources link to, each with all its addresses. One that
/// Hydrant can't download from still tells people why a result is missing.
const HOSTS: &[&[&str]] = &[
    &["akirabox.to", "akirabox.com"],
    &["buzzheavier.com", "bzzhr.to", "bzzhr.co"],
    &["datanodes.to"],
    &["dropdrive.rip"],
    &[
        "fileditchfiles.st",
        "itsfileditchfiles.st",
        "fileditchfiles.me",
        "fileditch.com",
    ],
    &["filekeeper.net"],
    &["filesyard.com"],
    &["fuckingfast.co"],
    &["gofile.io"],
    &["megadb.net"],
    &["pixeldrain.com"],
    &["rootz.so"],
    &["vikingfile.com", "vik1ngfile.site", "vik1ngf1le.online"],
];

/// All addresses of the file host that `address` belongs to.
pub fn find(address: &str) -> Option<&'static [&'static str]> {
    HOSTS
        .iter()
        .copied()
        .find(|host| browser::host_allowed(address, host))
}
