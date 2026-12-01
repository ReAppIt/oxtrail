//! Makes sure `apps/app/dist` exists, since the binary embeds it: a placeholder page until the UI is built.

use std::path::PathBuf;

const PLACEHOLDER: &str = "<!doctype html><html lang=\"en\"><title>Oxtrail</title>\
<p>This binary was built without its UI. Run <code>vp install</code> and <code>vp run build</code>, \
then build Oxtrail again.</p></html>";

fn main() {
    let dist = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"))
        .join("apps/app/dist");
    let index = dist.join("index.html");
    if !index.exists() {
        std::fs::create_dir_all(&dist).expect("create apps/app/dist");
        std::fs::write(&index, PLACEHOLDER).expect("write the placeholder index.html");
    }
    println!("cargo:rerun-if-changed={}", dist.display());
}
