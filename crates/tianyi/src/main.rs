fn main() {
    fsc_plugin::serve(Box::new(fsc_tianyi::TianyiBackend::default()));
}
