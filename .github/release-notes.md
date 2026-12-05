## Linux package

Download the x86-64 GNU/Linux archive and `SHA256SUMS` into the same directory. Run `sha256sum --check SHA256SUMS`, extract `teamagents` and put it on `PATH`. Before replacing a running installation, let in-flight work finish and run `teamagents stop` in each session.

## Start a session

In the project directory, run `teamagents provider list` to inspect available model providers. For a ChatGPT subscription, run `teamagents auth login` and then `TEAMAGENTS_PROVIDER=chatgpt teamagents chat`. See the [usage guide](https://github.com/seek-hope/TeamAgents#readme) for API keys, custom endpoints and session settings.

For a scripted task, use `teamagents exec TEXT`. Add `--check COMMAND` to require a passing run of that exact command before success. `teamagents help` lists the commands and options available in the installed binary.
