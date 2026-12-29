# Nexus worker installation

Build on the target Linux ABI in a trusted checkout. Use a fresh staging directory.
The root contains the binary and the dynamic loader and libraries reported by ldd.
Never run prepare on an untrusted executable.

```sh
cargo build --release --locked
stage=$(mktemp -d)
nexus/prepare target/release/kodama "$stage/root"
```

As the host integrator, provision a locked system user named `kodama-nexus` with
no home, no login and no supplementary groups. Check that unprivileged user
namespaces are enabled for that user and that sudo, prlimit and bwrap are
installed at the absolute paths in the two scripts. For a fresh install use

```sh
sudo install -d -m 0755 /opt/kodama
sudo install -m 0555 nexus/launch nexus/isolate /opt/kodama/
sudo cp -R "$stage/root" /opt/kodama/root
sudo chown -R root:root /opt/kodama
sudo chmod -R a+rX,go-w /opt/kodama
```

Keep these paths and their ancestors protected from the server and worker.
For upgrades replace the root as a unit. Grant the actual Kota service user
only the exact command below in a validated sudoers drop-in (replace `kota`
if necessary). Use pipes without a pseudo-terminal or input/output logging.

```
Defaults!/opt/kodama/isolate !use_pty, !log_input, !log_output
kota ALL=(kodama-nexus) NOPASSWD: /opt/kodama/isolate nexus
```

Set `KOTA_KODAMA_SANDBOX=/opt/kodama/launch` on the Kota service.
The server retains the key, Cones prices, model limits and all authorization.
Pass only stdin/stdout pipes and a diagnostic stderr, no inherited descriptors.
Verify the launcher with a fixture turn as the service user before enabling live
turns. A missing namespace, privilege switch or library must fail closed.
The launcher requires a service allowed to use the restricted sudo rule.
