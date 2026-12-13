#!/bin/sh
# The "Hey Grok" models from nothing to crates/wakeword/models, in order. CPU only; the whole run
# takes many hours on 8 cores (speech synthesis and training dominate) and several GB in
# $WAKEWORD_DATA.
#
# usage: run.sh [step ...]       (default: every step, in this order)
#   data      corpora, voices, audio packs
#   tts       synthetic speech
#   features  negative feature streams, training windows
#   round1    models from scratch, then again with their mined false accepts
#   round2    fine-tuned on more data and both rounds' false accepts
#   round3    the shipped recipe: s/m/l with only core confusables, `exact` without the near tier
#   verifier  the experimental second stage, behind the round-2 `m`
#   presets   thresholds on validation and unseen audio
#   evaluate  held-out evaluation and reports
#   install   containers and parity vectors into the crate, the evaluation slice, crate tests
set -eu
cd "$(dirname "$0")"
export WAKEWORD_DATA="${WAKEWORD_DATA:-$(cd ../.. && pwd)/.target/wakeword-data}"
P="${PYTHON:-python3}"
D="$WAKEWORD_DATA"
F="$D/feat"
M="$D/models"
H0="$F/hard_m_r0.npz"
mkdir -p "$D"

data() {
    ./download.sh
    $P voices.py
    $P pack.py --rm esc50 fleurs demand gtzan ami
}

tts() {
    $P tts.py
    $P tts.py --accent
}

features() {
    $P negatives.py ls100 musan fleurs_ru local
    $P windows.py --tag r0 --seed 0
    $P windows.py --tag r1b --seed 1
    # round 3: stronger voice warp, and the accent voices
    $P windows.py --tag w1 --seed 3 --pos-passes 6 --conf-passes 2 --splits train --warp 0.84,1.19,0.6
    $P windows.py --tag acc --seed 4 --pos-passes 8 --conf-passes 4 --rows train3 --warp 0.84,1.19,0.6
}

round1() {
    $P train.py --size m --tag r0 --wintag r0 --epochs 14 --qat-epochs 4
    $P mine.py "$M/m_r0.wwm"
    $P train.py --size m --tag r1 --wintag r0 --epochs 16 --qat-epochs 3 --hard "$H0"
    for s in s l; do
        $P train.py --size $s --tag r1 --wintag r0,r1b --epochs 16 --qat-epochs 3 --hard "$H0"
    done
    for s in s m l; do $P mine.py "$M/${s}_r1.wwm"; done
}

round2() {
    for s in "s 12" "m 14" "l 14"; do
        set -- $s
        $P train.py --size $1 --tag r2 --wintag r0,r1b --init "$M/$1_r1.pt" --epochs $2 --qat-epochs 3 --hard "$H0,$F/hard_$1_r1.npz"
    done
}

round3() {
    # stage A (m only): no confusables; its false accepts are mined for stage B
    $P finetune.py --tag m_r3a --arch m --init "$M/m_r2.pt" --conf-share 0 --pos-share 0.25 --lr 2e-3 \
        --hard "$H0,$F/hard_m_r1.npz" --epochs 14
    $P mine.py "$M/m_r3a.wwm" --thr 20
    C="--conf-set core --conf-share 0.05 --pos-share 0.25 --wintag r0,w1,acc --qat-epochs 3 --calib 2"
    $P finetune.py --tag m_r3 --arch m --init "$M/m_r3a.pt" $C --lr 1.5e-3 --epochs 12 \
        --hard "$H0,$F/hard_m_r1.npz,$F/hard_m_r3a.npz"
    for s in "s 16" "l 14"; do
        set -- $s
        $P finetune.py --tag $1_r3 --arch $1 --init "$M/$1_r2.pt" $C --lr 2e-3 --epochs $2 \
            --hard "$H0,$F/hard_$1_r1.npz,$F/hard_m_r3a.npz"
    done
    # exact: every confusable except the near tier, as in round 2
    $P finetune.py --tag x_r3a --arch m --near-weight 0 --init "$M/m_r2.pt" --lr 2e-3 --epochs 14 --qat-epochs 3 \
        --hard "$H0,$F/hard_m_r1.npz"
    $P finetune.py --tag x_r3 --arch m --near-weight 0 --init "$M/x_r3a.pt" --wintag r0,w1,acc --lr 1.5e-3 --epochs 12 \
        --qat-epochs 3 --calib 2 --hard "$H0,$F/hard_m_r1.npz,$F/hard_m_r3a.npz"
}

verifier() {
    $P verifier.py data --model "$M/m_r2.wwm"
    $P verifier.py train --size v2 --tag a
    $P verifier.py calibrate --model "$M/m_r2.wwm" --verifier "$M/verify_v2_a.wwm"
}

presets() {
    $P thresholds.py fetch
    for m in s_r3 m_r3 l_r3 x_r3; do $P thresholds.py "$M/$m.wwm"; done
}

evaluate() {
    mkdir -p "$D/reports"
    for m in s_r3 m_r3 l_r3 x_r3; do
        $P evaluate.py run "$M/$m.wwm"
        $P evaluate.py report "$M/$m.wwm" --md "$D/reports/$m.md"
    done
}

install() {
    $P install.py --s "$M/s_r3.wwm" --m "$M/m_r3.wwm" --l "$M/l_r3.wwm" --exact "$M/x_r3.wwm" \
        --verify "$M/verify_v2_a.wwm" --default m
    $P evaluate.py slice ../../crates/wakeword/models/hey_grok_m.wwm
    (cd ../../crates/wakeword && cargo test --features std)
}

[ $# -eq 0 ] && set -- data tts features round1 round2 round3 verifier presets evaluate install
for step in "$@"; do
    case "$step" in
        data|tts|features|round1|round2|round3|verifier|presets|evaluate|install) echo "== $step"; "$step" ;;
        *) echo "run.sh: unknown step $step" >&2; exit 2 ;;
    esac
done
