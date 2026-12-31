# Local Development Install

For a transactional user-local installation from locally built packages, run these commands from the repository root. Set `PACKAGE_OUTPUT_DIR` to the directory containing the built packages.

```sh
./scripts/install-local.sh stage "$PACKAGE_OUTPUT_DIR"
./scripts/install-local.sh switch
open-audioctl list --json
```

After verifying the daemon and Plasma widget, run `./scripts/install-local.sh accept`. To restore the previous installation, run `./scripts/install-local.sh rollback`. The switch also schedules an automatic rollback after ten minutes.
