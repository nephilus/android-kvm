{...}: {
  flake.actions-nix.workflows.".github/workflows/release.yml" = {
    name = "Release Android KVM";
    on.push.tags = ["v[0-9]+.[0-9]+.[0-9]+"];
    jobs.release = {
      "if" = "github.repository == 'nephilus/android-kvm'";
      runs-on = "ubuntu-24.04";
      timeout-minutes = 30;
      permissions.contents = "write";
      steps = [
        {
          name = "Check out the tagged source";
          uses = "actions/checkout@d23441a48e516b6c34aea4fa41551a30e30af803"; # v6
          "with".persist-credentials = false;
        }
        {
          name = "Install Linux build dependencies";
          run = ''
            sudo apt-get update
            sudo apt-get install -y --no-install-recommends pkg-config libx11-dev libxtst-dev
          '';
        }
        {
          name = "Test, build and verify release assets";
          run = ''
            cargo test --locked --release --bin android-kvm
            bash omarchy/package-release "$GITHUB_REF_NAME" "$RUNNER_TEMP/dist"
          '';
        }
        {
          name = "Publish the verified binaries and checksums";
          env.GH_TOKEN = "\${{ github.token }}";
          run = ''
            gh release create "$GITHUB_REF_NAME" "$RUNNER_TEMP/dist/"* \
              --verify-tag --title "Android KVM $GITHUB_REF_NAME" \
              --notes "Linux x86-64. [Install or update](https://github.com/$GITHUB_REPOSITORY/blob/$GITHUB_REF_NAME/README.md#install-on-omarchy)."
          '';
        }
      ];
    };
  };
}
