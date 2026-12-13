"""What is said: positives, confusables (hard negatives), tolerated phrases, long sentences.

Labelling policy:

* positive   "hey grok" with any of: optional pause or comma after "hey"; /h/, Russian /x/, voiced
             /ɦ/ or no onset at all ("эй, грок" / "ey grok"); the diphthong as eɪ / ɛɪ / ej / ɛj;
             any rhotic (approximant, tap, trill, uvular); the vowel as ɑ / ɒ / ɔ / o; final /k/.
             Also when a sentence follows without a pause.
* tolerated  "hey grok" + more of the same word ("hey groks", "hey grokking", "hey grokked"),
             the vowel as the diphthong oʊ ("hey groke"). A streaming detector cannot wait to see
             what follows the /k/, so these are neither trained as negatives nor counted as false
             accepts; their trigger rate is reported separately.
* negative   everything else, in particular "grok" without "hey", "hey" without "grok",
             "okay grok", "hi grok", "hello grok", and every single-phoneme neighbour.
"""

import functools
import itertools
import re

# ----------------------------------------------------------------------------------------------
# Accept pattern over a normalised espeak IPA string (stress, length, spaces, punctuation removed)
# ----------------------------------------------------------------------------------------------
_STRIP = re.compile(r"[ˈˌː\s,.!?;:\-—…'\"ʲ]")
_POS = re.compile(r"^[hxɦχ]?(e|ɛ)(ɪ|j|i)ɡ[ɹrɾʁʀ](ɑ|ɒ|ɔ|o)k$")
_TOL = re.compile(r"^[hxɦχ]?(e|ɛ)(ɪ|j|i)ɡ[ɹrɾʁʀ]((ɑ|ɒ|ɔ|o)k.+|(oʊ|əʊ)k.*)$")


def norm(ph):
    return _STRIP.sub("", ph.replace("g", "ɡ"))


def classify(ph):
    """'pos' | 'tol' | 'neg' for a phoneme string."""
    n = norm(ph)
    if _POS.match(n):
        return "pos"
    if _TOL.match(n):
        return "tol"
    return "neg"


# ----------------------------------------------------------------------------------------------
# Phoneme-level families. A phrase is six slots: H EY (sep) G R O K
# ----------------------------------------------------------------------------------------------
# For each family: the realisations used for positives (weighted) and the substitutions used for
# single-phoneme neighbours. Only phonemes that the family's voices were trained on are used.
FAMILIES = {
    "en-us": dict(
        H=[("h", 0.86), ("", 0.08), ("x", 0.0)],
        EY=[("ˈeɪ", 0.9), ("ˈɛɪ", 0.1)],
        G=[("ɡ", 1.0)],
        R=[("ɹ", 0.85), ("ɾ", 0.15)],
        O=[("ˈɑː", 0.55), ("ˈɔː", 0.15), ("ˈɔ", 0.12), ("ˈɑ", 0.10), ("ˈo", 0.08)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "ð", "m", "n", "w", "l", "f", "k", "dʒ", "ʃ", "j", "ɹ", "v", "ɡ"],
            EY=["ˈaɪ", "ˈiː", "ˈoʊ", "ˈuː", "ˈɛ", "ˈæ", "ˈɑː", "ˈʌ", "ˈɔɪ", "ˈaʊ", "ˈɪ", "ˈɜː"],
            G=["k", "b", "d", "f", "t", "p", "θ", "ʃ", ""],
            R=["l", "w", "j", ""],
            O=["ˈɛ", "ˈeɪ", "ˈiː", "ˈuː", "ˈæ", "ˈʌ", "ˈɪ", "ˈaɪ", "ˈaʊ", "ˈʊ", "ˈɜː"],
            K=["ɡ", "t", "p", "d", "b", "s", "ʃ", "f", "v", "z", "n", "m", "ŋ", "l", "tʃ", "θ", ""],
        ),
        extra_neg=["hˈeɪ ə ɡɹˈɑːk", "hˈeɪ ɡɹˈɑːlk", "hˈeɪ ɡɹˈɑːŋk", "hˈeɪ ɡɹˈɑːsk", "hˈeɪ ɡɹˈɑːft",
                   "hˈeɪ ðə ɡɹˈɑːk", "hˈeɪ sɡɹˈɑːk", "hˈeɪ ɡɹˈɑːmp", "hˈeɪ ɡɹˈɑːnt"],
        tol=["hˈeɪ ɡɹˈɑːks", "hˈeɪ ɡɹˈɑːkɪŋ", "hˈeɪ ɡɹˈɑːkt", "hˈeɪ ɡɹˈoʊk", "hˈeɪ ɡɹˈɑːki", "hˈeɪ ɡɹˈɑːkɚ"],
    ),
    "en-gb": dict(
        H=[("h", 0.9), ("", 0.1)],
        EY=[("ˈeɪ", 0.9), ("ˈɛɪ", 0.1)],
        G=[("ɡ", 1.0)],
        R=[("ɹ", 0.9), ("ɾ", 0.1)],
        O=[("ˈɒ", 0.6), ("ˈɔː", 0.15), ("ˈɑː", 0.15), ("ˈɔ", 0.10)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "ð", "m", "n", "w", "l", "f", "k", "dʒ", "ʃ", "j", "ɹ", "v", "ɡ"],
            EY=["ˈaɪ", "ˈiː", "ˈəʊ", "ˈuː", "ˈɛ", "ˈa", "ˈɑː", "ˈʌ", "ˈɔɪ", "ˈaʊ", "ˈɪ", "ˈɜː"],
            G=["k", "b", "d", "f", "t", "p", "θ", "ʃ", ""],
            R=["l", "w", "j", ""],
            O=["ˈɛ", "ˈeɪ", "ˈiː", "ˈuː", "ˈa", "ˈʌ", "ˈɪ", "ˈaɪ", "ˈaʊ", "ˈʊ", "ˈɜː"],
            K=["ɡ", "t", "p", "d", "b", "s", "ʃ", "f", "v", "z", "n", "m", "ŋ", "l", "tʃ", "θ", ""],
        ),
        extra_neg=["hˈeɪ ə ɡɹˈɒk", "hˈeɪ ɡɹˈɒlk", "hˈeɪ ɡɹˈɒŋk", "hˈeɪ ɡɹˈɒsk", "hˈeɪ ɡɹˈɒft",
                   "hˈeɪ ðə ɡɹˈɒk", "hˈeɪ sɡɹˈɒk", "hˈeɪ ɡɹˈɒmp", "hˈeɪ ɡɹˈɒnt"],
        tol=["hˈeɪ ɡɹˈɒks", "hˈeɪ ɡɹˈɒkɪŋ", "hˈeɪ ɡɹˈɒkt", "hˈeɪ ɡɹˈəʊk", "hˈeɪ ɡɹˈɒki", "hˈeɪ ɡɹˈɒkə"],
    ),
    # Russian voices driven with phonemes (the Cyrillic texts below go through espeak-ru as well).
    "ru": dict(
        H=[("x", 0.65), ("", 0.30), ("h", 0.0), ("ɣ", 0.0)],
        EY=[("ˈej", 0.6), ("ˈɛj", 0.4)],
        G=[("ɡ", 1.0)],
        R=[("r", 1.0)],
        O=[("ˈo", 1.0)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "m", "n", "l", "f", "k", "v", "ʃ"],
            EY=["ˈaj", "ˈoj", "ˈi", "ˈo", "ˈa", "ˈe"],
            G=["k", "b", "d", "f", "t", "p", "s", ""],
            R=["l", ""],
            O=["ˈa", "ˈi", "ˈu", "ˈe"],
            K=["t", "p", "s", "f", "m", "n", "l", "x", "ʃ", ""],
        ),
        extra_neg=["xˈej ɡʌrˈox", "xˈej ɡrʌzˈa", "xˈej strˈok", "xˈej srˈok", "xˈej urˈok", "xˈej iɡrˈok"],
        tol=["xˈej ɡrˈoka", "xˈej ɡrˈoku", "xˈej ɡrˈoki"],
    ),
    "de": dict(
        H=[("h", 0.9), ("", 0.1)],
        EY=[("ˈɛj", 0.5), ("ˈeːj", 0.2), ("ˈɛɪ", 0.3)],
        G=[("ɡ", 1.0)],
        R=[("r", 1.0)],
        O=[("ˈɔ", 0.8), ("ˈo", 0.2)],
        K=[("k", 1.0)],
        sub=dict(
            H=["z", "p", "b", "d", "t", "m", "n", "l", "f", "k", "v", "ʃ"],
            EY=["ˈaɪ", "ˈɔø", "ˈiː", "ˈoː", "ˈaː", "ˈuː", "ˈa"],
            G=["k", "b", "d", "f", "t", "p", "ʃ", ""],
            R=["l", ""],
            O=["ˈa", "ˈɪ", "ˈʊ", "ˈɛ", "ˈiː", "ˈuː"],
            K=["t", "p", "s", "f", "m", "n", "l", "x", "ʃ", ""],
        ),
        extra_neg=[],
        tol=["hˈɛj ɡrˈɔks", "hˈɛj ɡrˈɔkə"],
    ),
    "fr": dict(
        H=[("", 1.0)],
        EY=[("ˈɛj", 0.7), ("ˈej", 0.3)],
        G=[("ɡ", 1.0)],
        R=[("ʁ", 1.0)],
        O=[("ˈɔ", 0.7), ("ˈo", 0.3)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "m", "n", "l", "f", "k", "v", "ʃ"],
            EY=["ˈaj", "ˈi", "ˈo", "ˈa", "ˈu", "ˈy", "ˈe"],
            G=["k", "b", "d", "f", "t", "p", ""],
            R=["l", ""],
            O=["ˈa", "ˈi", "ˈu", "ˈɛ", "ˈy"],
            K=["ɡ", "t", "p", "s", "f", "m", "n", "l", "ʃ", "z", ""],
        ),
        extra_neg=[],
        tol=["ˈɛj ɡʁˈɔks"],
    ),
    "es": dict(
        H=[("x", 0.6), ("", 0.4)],
        EY=[("ˈeɪ", 1.0)],
        G=[("ɡ", 1.0)],
        R=[("ɾ", 0.7), ("r", 0.3)],
        O=[("ˈo", 1.0)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "m", "n", "l", "f", "k"],
            EY=["ˈaɪ", "ˈoɪ", "ˈi", "ˈo", "ˈa", "ˈu", "ˈe"],
            G=["k", "b", "d", "f", "t", "p", ""],
            R=["l", ""],
            O=["ˈa", "ˈi", "ˈu", "ˈe"],
            K=["t", "p", "s", "f", "m", "n", "l", ""],
        ),
        extra_neg=[],
        tol=["xˈeɪ ɡɾˈoks"],
    ),
    "pl": dict(
        H=[("x", 0.7), ("", 0.3)],
        EY=[("ˈɛj", 1.0)],
        G=[("ɡ", 1.0)],
        R=[("r", 1.0)],
        O=[("ˈɔ", 1.0)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "m", "n", "l", "f", "k", "v", "ʃ"],
            EY=["ˈaj", "ˈɔj", "ˈi", "ˈɔ", "ˈa", "ˈu", "ˈɛ"],
            G=["k", "b", "d", "f", "t", "p", ""],
            R=["l", ""],
            O=["ˈa", "ˈi", "ˈu", "ˈɛ"],
            K=["t", "p", "s", "f", "m", "n", "l", "x", "ʃ", ""],
        ),
        extra_neg=[],
        tol=["xˈɛj ɡrˈɔki"],
    ),
    "it": dict(
        H=[("", 1.0)],
        EY=[("ˈɛi", 0.6), ("ˈei", 0.4)],
        G=[("ɡ", 1.0)],
        R=[("ɾ", 0.6), ("r", 0.4)],
        O=[("ˈo", 0.5), ("ˈɔ", 0.5)],
        K=[("k", 1.0)],
        sub=dict(
            H=["s", "p", "b", "d", "t", "m", "n", "l", "f", "k", "v"],
            EY=["ˈai", "ˈoi", "ˈi", "ˈo", "ˈa", "ˈu", "ˈe"],
            G=["k", "b", "d", "f", "t", "p", ""],
            R=["l", ""],
            O=["ˈa", "ˈi", "ˈu", "ˈe"],
            K=["t", "p", "s", "f", "m", "n", "l", ""],
        ),
        extra_neg=[],
        tol=["ˈɛi ɡɾˈɔkːo"],
    ),
}

SEPS = [(" ", 0.62), (", ", 0.26), ("! ", 0.06), (". ", 0.06)]
ENDS = [("", 0.55), (".", 0.2), ("!", 0.15), ("?", 0.10)]


def _pick(rng, options):
    opts = [(o, w) for o, w in options if w > 0]
    tot = sum(w for _, w in opts)
    x = rng.random() * tot
    for o, w in opts:
        x -= w
        if x <= 0:
            return o
    return opts[-1][0]


def _base(fam):
    f = FAMILIES[fam]
    return {s: f[s][0][0] if f[s][0][1] > 0 else next(o for o, w in f[s] if w > 0) for s in "H EY G R O K".split()}


def _join(slots, sep=" ", end=""):
    return slots["H"] + slots["EY"] + sep + slots["G"] + slots["R"] + slots["O"] + slots["K"] + end


def positive_phonemes(fam, rng):
    """A random positive realisation: (phoneme string, variant key)."""
    f = FAMILIES[fam]
    slots = {s: _pick(rng, f[s]) for s in "H EY G R O K".split()}
    sep = _pick(rng, SEPS)
    end = _pick(rng, ENDS)
    ph = _join(slots, sep, end)
    assert classify(ph) == "pos", ph
    key = "pause" if sep != " " else "plain"
    if slots["H"] == "":
        key += "+nohey_h"
    return ph, key


def neighbour_phonemes(fam):
    """All single-phoneme neighbours of the family's base phrase: [(key, phoneme string, class)]."""
    f = FAMILIES[fam]
    base = _base(fam)
    out = []
    for slot, subs in f["sub"].items():
        for s in subs:
            slots = dict(base)
            slots[slot] = s
            ph = _join(slots)
            cls = classify(ph)
            if cls == "pos":
                continue  # e.g. dropping the onset: positive by policy
            name = f"{slot}>{s.replace('ˈ', '') or '0'}"
            out.append((f"sub:{name}", ph, cls))
    for i, ph in enumerate(f["extra_neg"]):
        assert classify(ph) == "neg", ph
        out.append((f"ins:{norm(ph)}", ph, "neg"))
    for ph in f["tol"]:
        assert classify(ph) == "tol", ph
        out.append((f"tol:{norm(ph)}", ph, "tol"))
    return out


# ----------------------------------------------------------------------------------------------
# Text phrases (go through each voice's own grapheme-to-phoneme front-end)
# ----------------------------------------------------------------------------------------------
EN_POS_TEXT = ["Hey Grok", "Hey, Grok!", "Hey Grok.", "hey grok?", "Hey, Grok.", "Hey Grock!", "Hey... Grok"]

# Core confusables: the ones the confusable matrix reports by name.
EN_CONF_CORE = [
    "grok", "hey", "Grok!", "hey hey", "hey you", "hey there", "okay grok", "hi grok", "hello grok",
    "yo grok", "oh grok", "the grok", "a grok", "my grok", "ask grok", "so grok", "grok grok",
    "hey rock", "hey Greg", "hey grog", "hey Brock", "hey crock", "hey croc", "hey grow", "hey grab",
    "hey Google", "hey Jarvis", "hey Siri", "okay Google", "Alexa", "a rock", "hate rock", "hey rug",
    "hey frog", "hey dog", "great rock", "hey Craig", "hey bro", "a grog", "hey grandma", "pay Grok",
    "say grok", "they grok", "hey groove", "hey Greek", "hey gross", "hey grocer", "hey groggy",
    "hey Rocky", "hey doc", "hey clock", "hey block", "hey flock", "hey shock", "hey knock", "hey Jock",
    "hey Glock", "hey grape", "hey great", "hey grass", "hey graph", "hey Grace", "hey Grant", "hey Gru",
    "hey grump", "hey Rick", "heck rock", "head rock", "hard rock", "hay rack", "a crock", "eight rocks",
    "Iraq", "play rock", "grey rock", "grey croc", "hey guys", "hey girl", "hey Gregor", "hey crocodile",
    "hey Kroger", "they grow", "hey Greta", "hey Rob", "hey Bob", "hey God", "hey Rod", "hey grot",
    "hey drunk", "hey truck", "hey Drake", "hey brook", "hey crook", "hey grook", "hey rook", "hey look",
    "bedrock", "shamrock", "day grog", "may rock", "hey a rock", "hey, rock on", "hey gawk", "hey hawk",
    "hey grok it", "A.I. rock", "hey, drop", "hey, crop", "hey prop", "hey grub", "hey grid", "hey grin",
    "hey grip", "hey group", "hey Garrick", "hey Derek", "hey Eric", "aid rock", "eight grok",
]
EN_TOL_TEXT = ["hey groks", "hey grokking", "hey grokked"]

RU_POS_TEXT = ["хей грок", "хэй грок", "хей, грок!", "хэй, грок", "эй грок", "эй, грок!", "хей грок.", "хэй... грок"]
RU_CONF_CORE = [
    "грок", "хей", "эй", "эй, брат", "хей, рок", "гроб", "грог", "крок", "горох", "строк", "срок", "урок",
    "игрок", "окей, грок", "привет, грок", "алло, грок", "хей, гром", "хей, грот", "хей, гроб", "хей, друг",
    "хей, крот", "эй, рок", "хей, брок", "хей, гроза", "хей, грек", "хей, грач", "хей, грош", "хей, град",
    "хей, грипп", "хей, грех", "хей, круг", "эй, друг", "эй, срок", "эй, порог", "хей, игрок", "хей, урок",
    "в срок", "хей, гугл", "алиса", "окей, гугл", "привет, сири", "эй, гром", "хей, брат", "хей, горох",
    "хей, крок", "хей, глок", "хей, грак", "хей, грук", "хей, грик", "сей грок", "бей грок", "дай грок",
    "мой грок", "твой грок", "чей грок", "лей грок", "пей грок", "хай грок", "хой грок", "эй, народ",
    "хей, народ", "эй, игрок", "грок, привет", "хей, ребята", "эй, ты", "хей, рог", "пирог", "творог",
]

UK_POS_TEXT = ["хей ґрок", "хей, ґрок!", "гей ґрок", "ей ґрок", "хей ґрок."]
UK_CONF_CORE = [
    "ґрок", "хей", "хей брок", "хей крок", "хей рок", "хей ґрот", "хей ґроп", "хей ґром", "хей ґрос",
    "сей ґрок", "бей ґрок", "дей ґрок", "хай ґрок", "хой ґрок", "хей ґрак", "хей ґрик", "хей ґрук",
    "хей ґлок", "окей ґрок", "привіт ґрок", "хей друже", "хей горох", "урок", "крок", "хей ґрох",
]

# ----------------------------------------------------------------------------------------------
# Long sentences: the device's own voice, TV-like speech. All negatives.
# ----------------------------------------------------------------------------------------------
EN_SENT_GROK = [
    "I asked Grok about the weather and it gave me a long answer.",
    "Grok is an A.I. assistant developed by x A.I.",
    "The word grok means to understand something deeply.",
    "You can ask Grok to summarize the article for you.",
    "According to Grok, the meeting starts at noon.",
    "I don't think Grok knows the answer to that question.",
    "Let me check with Grok and get back to you.",
    "Okay, Grok says it will rain tomorrow.",
    "My Grok station is listening all day long.",
    "So Grok, what do you think about this plan?",
    "Tell Grok to turn on the lights in the kitchen.",
    "Thanks, Grok, that was really helpful.",
    "Is Grok still running on the device?",
    "I really like how Grok explains complicated things.",
    "Hello Grok, good morning, how are you today?",
    "Okay Grok, start the timer for ten minutes.",
    "Do you grok what I am saying to you?",
    "It takes a while to grok this concept properly.",
    "Yesterday Grok told me a joke about a frog on a rock.",
    "This is Grok. How can I help you today?",
    "I am Grok, your assistant. The call has started.",
    "Grok here. I found three results for your question.",
    "Sorry, Grok could not reach the server, please try again later.",
    "We compared Grok with the other assistants last week.",
    "Did you say grok or did you say rock?",
    "People say they grok it, but they really do not.",
    "Greg and Craig asked Grok to book a table.",
]
EN_SENT_HEY = [
    "Hey, what are you doing this weekend?",
    "Hey there, how can I help you today?",
    "Hey, wait a minute, that is not what I said.",
    "She said hey and walked right past the rock.",
    "Hey Google, what's the weather like today?",
    "Hey Siri, set an alarm for seven in the morning.",
    "Alexa, play some music in the living room.",
    "Hey Jarvis, open the garage door please.",
    "Hey Greg, can you pass the salt?",
    "Hey Craig, long time no see, how have you been?",
    "Hey Brock, are you coming to the party tonight?",
    "Hey bro, check this out, it is amazing.",
    "Hey grandma, how are you feeling today?",
    "Hey guys, welcome back to the channel.",
    "Hey, great job on the presentation yesterday.",
    "Hey, grab your coat, we are leaving right now.",
    "Hey, growing tomatoes is harder than it looks.",
    "Hey, rock music is not for everyone.",
    "The frog jumped off the rock into the pond.",
    "A crocodile was lying on the grey rock by the river.",
    "They grow tomatoes and peppers in the garden.",
    "He plays hard rock on the weekends with his friends.",
    "The crock pot has been cooking since eight o'clock.",
    "Hay is stored in the rack behind the barn.",
    "Okay, great, I will see you at the clock tower.",
    "Hey, drop it right now and step back.",
    "The grey croc snapped at the passing duck.",
    "Hey, Rocky is on television again tonight.",
]
EN_SENT_GENERIC = [
    "The weather today is partly cloudy with a high of twenty two degrees.",
    "Your next meeting starts in fifteen minutes in the main conference room.",
    "I have added milk, eggs and bread to your shopping list.",
    "The capital of France is Paris, and its population is about two million.",
    "Here is a summary of the latest news from around the world.",
    "The timer is set for ten minutes, I will let you know when it is done.",
    "Sorry, I did not catch that, could you please repeat the question?",
    "The quick brown fox jumps over the lazy dog near the river bank.",
    "To reset the device, hold the power button for six seconds.",
    "The file has been uploaded and the build finished without errors.",
    "Turn left at the next intersection and continue for two kilometres.",
    "Scientists have discovered a new species of frog in the rain forest.",
    "The stock market closed higher today after a volatile session.",
    "Remember to drink water and take a short break every hour.",
    "The recipe calls for two cups of flour, one egg and a pinch of salt.",
    "In nineteen sixty nine, humans landed on the moon for the first time.",
    "The train to the airport leaves from platform four every twenty minutes.",
    "I can set a reminder, play music, or answer questions for you.",
    "The battery is at twenty percent, please connect the charger soon.",
    "Good morning! It is seven thirty, and here is your schedule for today.",
    "Once upon a time there was a small village at the foot of a mountain.",
    "The password was received and the station is now connected to the network.",
    "Let me think about that for a moment before I give you an answer.",
    "There are three new messages from your bot and one missed call.",
    "The concert was great, the band played rock and jazz until midnight.",
    "A group of students gathered around the clock in the square.",
    "The program crashed because of a missing semicolon on line forty two.",
    "He grabbed his bag, locked the door, and ran to catch the bus.",
    "Economists expect growth to slow down in the second half of the year.",
    "This is a test of the emergency broadcast system, this is only a test.",
]
RU_SENT = [
    "Я спросил у Грока, какая завтра будет погода.",
    "Грок — это искусственный интеллект, который отвечает на вопросы.",
    "Спроси у Грока, он наверняка знает ответ.",
    "Скажи Гроку, чтобы он включил свет на кухне.",
    "Привет, Грок, доброе утро, как дела?",
    "Окей, Грок, поставь таймер на десять минут.",
    "Это Грок. Чем я могу вам помочь?",
    "Грок сказал, что завтра будет дождь.",
    "Эй, ты куда пошёл, подожди меня!",
    "Хей, привет, как у тебя дела?",
    "Эй, брат, подожди меня у входа.",
    "Сегодня у нас урок математики и физики.",
    "Он пришёл точно в срок и принёс все документы.",
    "Игрок забил гол на последней минуте матча.",
    "Гром гремел всю ночь, и шёл сильный дождь.",
    "Мой друг играет рок на гитаре по выходным.",
    "На завтрак был творог со сметаной и пирог с яблоками.",
    "Погода сегодня облачная, температура около двадцати градусов.",
    "Ваша следующая встреча начнётся через пятнадцать минут.",
    "Я добавил молоко, яйца и хлеб в список покупок.",
    "Столица России — Москва, в ней живёт более двенадцати миллионов человек.",
    "Таймер установлен на десять минут, я сообщу, когда время выйдет.",
    "Извините, я не расслышал, повторите, пожалуйста, вопрос.",
    "Поезд в аэропорт отправляется с четвёртой платформы каждые двадцать минут.",
    "Заряд батареи двадцать процентов, подключите зарядное устройство.",
    "Файл загружен, сборка завершилась без ошибок.",
    "Жили-были дед да баба, и была у них курочка Ряба.",
    "Учёные обнаружили новый вид лягушек в тропическом лесу.",
    "Поверните налево на следующем перекрёстке и двигайтесь два километра.",
    "Доброе утро! Сейчас половина восьмого, вот ваше расписание на сегодня.",
    "Гроза началась внезапно, и все побежали под крышу.",
    "Хей, ребята, добро пожаловать на наш канал.",
    "Эй, народ, кто хочет чаю с пирогом?",
    "Горох и фасоль растут на грядке за домом.",
]


_SENT_POS = re.compile(r"(^|[^a-zа-яё])(hey|хей|хэй|эй)[\s,.!?…-]*(grok|грок)([^a-zа-яё]|$)")


def sentence_is_negative(text):
    return _SENT_POS.search(text.lower()) is None


# Continuations and lead-ins for "hey grok" inside a sentence (positives) and, with the same
# carriers, for confusables (so that "followed by speech" is not a cue for either class).
EN_CONT = [
    "what time is it", "what's the weather like today", "tell me a joke", "call my bot", "are you there",
    "can you hear me", "turn on the lights", "how are you", "I have a question", "what's up", "stop",
    "set a timer for five minutes", "play some music", "good morning", "wake up", "listen", "who are you",
    "help me with this", "start a call", "what is the capital of France", "open the door", "read my messages",
    "how far is the moon", "let's talk", "one more thing", "never mind", "please answer", "do you know the way",
]
EN_LEAD = ["um", "so", "okay", "well", "and", "right", "oh", "alright"]
RU_CONT = [
    "который час", "какая сегодня погода", "расскажи анекдот", "ты меня слышишь", "включи свет", "как дела",
    "у меня вопрос", "поставь таймер на пять минут", "доброе утро", "позвони боту", "что нового", "стоп",
    "помоги мне", "давай поговорим", "ты здесь", "прочитай сообщения", "ответь пожалуйста", "слушай",
]
RU_LEAD = ["ну", "так", "окей", "а", "ладно", "о"]


# ----------------------------------------------------------------------------------------------
# Two tiers of confusables. A 20 kB network in a noisy room cannot reject phrases one phoneme away
# from an accepted realisation ("hey grog", "pay grok", "hi grok", "okay grok") without capping
# the score of the phrase itself.
#   near  within ONE IPA symbol of an accepted realisation, or an accepted realisation with other
#         speech directly in front of it ("okay grok"). The wide models are not trained on them
#         as negatives; the station's speech-to-text confirmation rejects them.
#   far   everything else: "grok" alone, "hey" alone, "hey Greg", "hey Google", "hello grok", ...
# ----------------------------------------------------------------------------------------------
@functools.lru_cache(maxsize=None)
def accepted():
    """All accepted realisations (normalised IPA strings) over all voice families."""
    out = set()
    for fam in FAMILIES.values():
        opts = [[o for o, _w in fam[s]] for s in "H EY G R O K".split()]
        for h, ey, g, r, o, k in itertools.product(*opts):
            n = norm(h + ey + g + r + o + k)
            if classify(n) == "pos":
                out.add(n)
    # realisations the accept pattern allows beyond the families' lists
    for h in ("", "h", "x"):
        for ey in ("eɪ", "ɛɪ", "ej", "ɛj"):
            for r in "ɹrɾ":
                for o in "ɑɒɔo":
                    out.add(h + ey + "ɡ" + r + o + "k")
    return frozenset(out)


_HALF = re.compile(r"^([hxɦχ]?(e|ɛ)(ɪ|j|i)|[ɡk][ɹrɾʁʀ](ɑ|ɒ|ɔ|o)[kɡ])$")


def _lev(a, b):
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb)))
        prev = cur
    return prev[-1]


@functools.lru_cache(maxsize=None)
def distances(ph):
    """(edit distance to the nearest accepted realisation, the same for the best-matching END of
    the phrase): IPA symbols after phrases.norm()."""
    n = norm(ph)
    acc = accepted()
    full = min(_lev(n, a) for a in acc)
    suf = min(min(_lev(n[-(len(a) + k):], a) for k in (-1, 0, 1) if len(a) + k > 0) for a in acc)
    return full, suf


@functools.lru_cache(maxsize=None)
def tier(ph):
    """'pos' | 'tol' | 'near' | 'far' for a phoneme string (core phrase only): near = within one
    symbol of an accepted realisation, or ending in one."""
    c = classify(ph)
    if c != "neg":
        return c
    if _HALF.match(norm(ph)):
        return "far"  # one of the two words on its own is never "near", whatever its edit distance
    full, suf = distances(ph)
    return "near" if full <= 1 or suf == 0 else "far"


def key_tiers(rows):
    """key -> tier, from manifest rows (uses the rows without lead-in / continuation; a key whose
    rows disagree between voice families takes the majority)."""
    votes = {}
    for r in rows:
        if r["cat"] not in ("conf", "tol") or r.get("lead") or r.get("cont") or not r.get("ph"):
            continue
        t = tier(r["ph"].rstrip(".!?,… "))
        votes.setdefault(r["key"], {}).setdefault(t, 0)
        votes[r["key"]][t] += 1
    out = {k: max(v, key=v.get) for k, v in votes.items()}
    for r in rows:  # keys that only occur with carriers
        if r["cat"] in ("conf", "tol") and r["key"] not in out:
            out[r["key"]] = "near" if r["key"].startswith(("sub:", "ins:")) else "far"
    return out


def native(ph):
    """True if the phoneme string has none of the English-only symbols (tts.py --accent)."""
    return not any(x in ph for x in ("ɹ", "ɒ", "ɑ", "eɪ", "ɚ", "ɜ"))
