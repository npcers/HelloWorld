#![windows_subsystem = "windows"]

fn main() {
    fsc_plugin::serve(Box::new(fsc_webdav::WebdavBackend::default()));
}
