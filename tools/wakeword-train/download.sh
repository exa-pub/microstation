#!/usr/bin/env bash
# Download the corpora that are kept as audio (noise beds, room responses, the held-out test
# speech). The bulk training negatives (LibriSpeech train-clean-100, MUSAN, FLEURS-ru train,
# GTZAN, AMI) are not downloaded here: pack.py and negatives.py stream them from the network
# straight into packs / features.
#
# usage: download.sh [group ...]     groups: mit esc50 demand ls fleurs      (default: all)
# Everything lands in $WAKEWORD_DATA/raw (default <repo>/.target/wakeword-data/raw); idempotent.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
RAW="${WAKEWORD_DATA:-$HERE/../../.target/wakeword-data}/raw"
mkdir -p "$RAW"
OPENSLR="${OPENSLR:-https://www.openslr.org/resources}"

fetch() { curl -fL --retry 5 --retry-delay 5 -sS "$1"; }
have() { [ -e "$RAW/$1/.done" ]; }
mark() { touch "$RAW/$1/.done"; echo "done: $1 ($(du -sh "$RAW/$1" | cut -f1))"; }

ls_part() {
  local name="$1"
  have "librispeech/$name" && return 0
  mkdir -p "$RAW/librispeech/$name"
  fetch "$OPENSLR/12/$name.tar.gz" | tar xz -C "$RAW/librispeech/$name" --strip-components=2 || return 1
  mark "librispeech/$name"
}

# test-clean / test-other: held-out negatives; dev-clean: training (babble, snippets, text for TTS)
do_ls() { ls_part test-clean; ls_part test-other; ls_part dev-clean; }

do_mit() {
  have mit_rir && return 0
  mkdir -p "$RAW/mit_rir"
  fetch "https://mcdermottlab.mit.edu/Reverb/IRMAudio/Audio.zip" > "$RAW/mit_rir/Audio.zip" || return 1
  python3 -c "import zipfile,sys; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "$RAW/mit_rir/Audio.zip" "$RAW/mit_rir" && rm -f "$RAW/mit_rir/Audio.zip"
  mark mit_rir
}

do_esc50() {
  have esc50 && return 0
  mkdir -p "$RAW/esc50"
  fetch "https://github.com/karoldvl/ESC-50/archive/master.tar.gz" | tar xz -C "$RAW/esc50" --strip-components=1 --wildcards '*/audio/*' '*/meta/*' || return 1
  mark esc50
}

do_demand() {
  have demand && return 0
  mkdir -p "$RAW/demand"
  for env in DKITCHEN DLIVING DWASHING OOFFICE OMEETING OHALLWAY PCAFETER PRESTO TCAR STRAFFIC NPARK TBUS TMETRO SPSQUARE; do
    [ -d "$RAW/demand/$env" ] && continue
    fetch "https://zenodo.org/records/1227121/files/${env}_16k.zip?download=1" > "$RAW/demand/$env.zip" || { rm -f "$RAW/demand/$env.zip"; continue; }
    python3 - "$RAW/demand/$env.zip" "$RAW/demand" <<'PY'
import sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
for n in z.namelist():
    if n.endswith("ch01.wav"):
        z.extract(n, sys.argv[2])
PY
    rm -f "$RAW/demand/$env.zip"
  done
  mark demand
}

do_fleurs() {
  have fleurs && return 0
  for part in dev test; do
    mkdir -p "$RAW/fleurs/ru_ru/$part"
    fetch "https://huggingface.co/datasets/google/fleurs/resolve/main/data/ru_ru/audio/$part.tar.gz" | tar xz -C "$RAW/fleurs/ru_ru/$part" --strip-components=1 || return 1
  done
  mark fleurs
}

groups=("$@"); [ ${#groups[@]} -eq 0 ] && groups=(mit esc50 demand ls fleurs)
for g in "${groups[@]}"; do
  echo "== $g $(date +%T)"; "do_$g" || echo "FAILED: $g"
done
df -h "$RAW" | tail -1
