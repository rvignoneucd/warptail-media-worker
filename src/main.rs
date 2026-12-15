fn main() {
    warptail_worker::worker_cmd::run(std::env::args().skip(1).collect());
}
