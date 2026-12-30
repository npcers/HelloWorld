#![windows_subsystem = "windows"]

fn main() {
    fsc_plugin::serve(Box::new(fsc_quark::QuarkBackend::default()));
}
