# Provision the example locally

This optional experiment connects the Python kernel to a separately installed [TGR-READOUT-05 worker](https://github.com/patrickdugan/TranscendgramReals/blob/c363d2f1de82e6f04f7a7d6bfd67f97d135c27ab/research/certified_token_readout/readout05/README.md) over stdin and stdout. It adds no packages to the normal Prime Agent installation. The worker computes the full vocabulary and verifies speculative row substitutions against greedy Qwen3-1.7B. Acceleration is specific to the pinned CPU and software stack. Other hosts can run the stock path.

Use a trusted, user-owned installation. Review the pinned upstream worker and build scripts before running them. The skill only looks under `~/.local/share/prime-agent/row-transfer`. There is no executable path in its call arguments. Create the following layout on an eligible Linux host, with the files and virtual environment outside the project being analyzed.

```text
row-transfer/
  venv/bin/python
  readout05/worker.py    (with sibling modules and a locally built packed.so)
  qwen/oci.json          (with all verified checkpoint files)
```

The accelerated path was tested with AMD EPYC 9V74, AVX-512 BF16, GCC 14, OpenMP and four CPU threads. Plan for roughly 7 GiB resident per active worker plus memory for the host and other processes. The checkpoint alone is about 4 GB on disk. The one-time fetch below also verifies the upstream stress fixture. Network access is needed for setup. Use a fresh directory for these commands.

```bash
set -eu
base="$HOME/.local/share/prime-agent/row-transfer"
mkdir -p "$base"
git clone --no-checkout https://github.com/patrickdugan/TranscendgramReals.git "$base/source"
git -C "$base/source" checkout --detach c363d2f1de82e6f04f7a7d6bfd67f97d135c27ab
research="$base/source/research/certified_token_readout"
python3.12 -m venv "$base/venv"
py="$base/venv/bin/python"
"$py" -m pip install --index-url https://download.pytorch.org/whl/cpu torch==2.9.1+cpu
"$py" -m pip install -r "$research/readout04/requirements.txt"
W="$base/model" PY="$py" CORES=0-3 bash "$research/readout04/run.sh" fetch
ln -s "$base/model/qwen" "$base/qwen"
ln -s "$research/readout05" "$base/readout05"
(cd "$base/readout05" && bash build.sh)
```

Choose four allowed CPU IDs for `CORES`. Skip the last build command on unsupported CPUs and expect stock results. Do not copy native libraries between CPUs. For diagnostics, run the pinned worker directly with the same checkpoint and review stderr locally.

To load the example for a session, pass the absolute directory of the reviewed skill from your Prime Agent checkout.

```bash
prime-agent --skill "$PWD/examples/skills/row-transfer"
```

For a personal installation, copy this directory as `~/.prime/agent/skills/row-transfer` and start a fresh session outside the configuration directory. Project-local skills under a repository's `.prime/agent/skills` are Markdown-only. Use the [checked example](SKILL.md) in the Python kernel. Neither setup changes remote decoding. Remove the explicit skill path or personal copy to disable it.
