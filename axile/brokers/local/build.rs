#[path = "../../shared/trace/build_id.rs"]
mod build_id;
fn main() {
    build_id::emit(".", include_str!("trace-inputs.txt"))
}
