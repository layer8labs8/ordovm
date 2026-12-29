#[path = "../../build/windows_resources.rs"]
mod windows_resources;

fn main() {
    windows_resources::add("ordovm-gui.exe", "OrdoVM");
}
