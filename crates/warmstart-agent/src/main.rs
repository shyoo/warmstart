//! Native `warmstart-agent` CLI replacing `src/agentcli/`.

fn main() {
    std::process::exit(warmstart_agent::main_entry());
}
