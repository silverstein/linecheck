// ──────────────────────────────────────────────────────────────
// Alignment engine — matches recognized speech to script position.
//
//   ASR text (noisy, streaming) ──▶ AlignmentEngine ──▶ script position
//
// WORD-LEVEL alignment. The reference script is stored as a flat WORD
// sequence with a word→sentence map. Each update, the recent recognized
// words are aligned against a BOUNDED band of reference words around the
// current cursor using a local, monotonic dynamic-programming alignment
// (Smith-Waterman style): a match/substitution advances the diagonal, a
// skipped reference word is a deletion, an extra spoken word is an
// insertion. The reference word under the LAST matched query word becomes
// the cursor; its sentence index is what the tracker follows.
//
// This replaces an earlier char-bigram-over-sentences matcher whose Dice
// score was dominated by sentence length, so a short recognized fragment
// could score HIGHER on a coincidental distant sentence than on the true
// long one it came from -- and, being forward-only, jump there and stick.
// Word-level runs are discriminative: a coincidence yields isolated single
// word hits that local alignment resets to zero, while genuine reading
// yields a contiguous run. This is the reading-tutor / karaoke-alignment
// standard.
// ──────────────────────────────────────────────────────────────

/// Result of an alignment attempt.
#[derive(Debug, Clone)]
pub struct AlignResult {
    /// Whether a confident match was found.
    pub matched: bool,
    /// Best matching position (sentence index in the flat list).
    pub position: usize,
    /// 0-based display-word index within `position` (whitespace-delimited),
    /// when a match was found.
    pub word_index: Option<usize>,
    /// Confidence score (0.0–1.0): match density along the aligned path.
    pub confidence: f32,
    /// Whether the speaker appears to be ad-libbing (no match found).
    pub ad_libbing: bool,
}

/// Fuzzy per-word match bar: two words count as the "same" word when their
/// character-bigram Dice similarity clears this (tolerates ASR errors and
/// plurals, e.g. "supplements" vs "supplement"). Exact matches score 1.0.
const WORD_MATCH: f32 = 0.7;
/// Score charged for aligning two non-matching words on the diagonal. Strongly
/// negative so the path prefers a gap (or a local restart) over pairing up
/// unrelated words.
const MISMATCH_PENALTY: f32 = -1.0;
/// Score charged for an insertion (extra spoken word) or deletion (skipped
/// reference word). Cheap enough to bridge a couple of skipped/ad-libbed words
/// inside a run, dear enough that scattered coincidental hits don't add up.
const GAP_PENALTY: f32 = -0.5;
/// Minimum matched words on the best path to accept a match at all (one
/// coincidental word is never enough; require a short run).
const MIN_MATCH_WORDS: usize = 2;
/// Minimum match density (matched words / path length) to accept a match.
const COVERAGE_THRESHOLD: f32 = 0.5;
/// Per-word distance cost that biases endpoint selection toward the cursor.
/// Scripts repeat phrases (e.g. "St. John's Wort", "garlic extract" recur), so a
/// messy recognized tail can match a FORWARD occurrence as well as the near one;
/// without a continuity cost the cursor jumps ahead to the repeat. Subtracted per
/// reference word of distance from the cursor when choosing the best endpoint, so
/// a distant occurrence must be clearly stronger to win. Small enough that a
/// normal next-sentence advance (whose near alternative has no match at all) is
/// never blocked; the acceptance threshold still uses the raw density.
const WORD_LOCALITY: f32 = 0.06;

/// Longest run of recognized words joined to match one long script word (and
/// vice versa). Three covers the common drug-name splits.
const MAX_SPLIT: usize = 3;
/// Only words at least this long are candidates for split/joined matching.
const SPLIT_MIN_LEN: usize = 6;
/// Phonetic matching only applies when both words are at least this long, so
/// short common words never match on sound alone.
const PHONETIC_MIN_LEN: usize = 5;
/// Minimum similarity of two phonetic keys (normalized edit distance) for a
/// sound-alike match.
const PHONETIC_MATCH: f32 = 0.8;
/// Score a sound-alike match earns (just above [`WORD_MATCH`]) -- weaker than
/// an exact or spelled-alike match so it never outranks one.
const PHONETIC_SCORE: f32 = 0.75;

/// Internal result of a windowed search: the reference word the alignment
/// ends on, its sentence, a confidence, and whether it clears the bar.
/// How far (in sentences) a second match must be from the best one to count as
/// a separate copy of repeated text in [`AlignmentEngine::locate_global`].
const REPEAT_GAP: usize = 3;
/// A second match scoring at least this fraction of the best one is treated as
/// the same text repeated (a sound-alike near miss scores well below).
const REPEAT_SCORE_RATIO: f32 = 0.9;

struct SearchHit {
    /// Raw alignment score at the endpoint (sum of word similarities less
    /// penalties): stronger for exact words than for sound-alikes.
    score: f32,
    end_word: usize,
    sentence: usize,
    word_index: usize,
    confidence: f32,
    matched: bool,
    matched_words: usize,
}

/// A whole-script match found by [`AlignmentEngine::locate_global`], used by
/// the tracker's relocator to recover from a real skip (or a jump back) that
/// lies outside the local search band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlobalHit {
    /// Sentence the alignment ends on.
    pub sentence: usize,
    /// Reference word the alignment ends on (strictly increases as the reader
    /// keeps reading in the same region).
    pub end_word: usize,
    /// 0-based display-word index within `sentence`.
    pub word_index: usize,
    /// Matched words on the aligned path.
    pub matched_words: usize,
    /// Match density along the aligned path (0.0-1.0).
    pub confidence: f32,
    /// Another, distant passage matches about as well: the script repeats this
    /// text, so the words alone can't say which copy is being read. Callers
    /// should wait for words past the repeated part before moving.
    pub ambiguous: bool,
}

/// Tracks the speaker's position in the script via word-level text alignment.
pub struct AlignmentEngine {
    /// Flat list of normalized spoken reference words.
    words: Vec<String>,
    /// Sentence index for each reference word.
    word_sentence: Vec<usize>,
    /// 0-based display-word index within its sentence for each reference word.
    word_in_sentence: Vec<usize>,
    /// First reference-word index of each sentence (for cursor mapping).
    sentence_first_word: Vec<usize>,
    /// Number of sentences (some may contribute zero words).
    sentence_count: usize,
    /// Current estimated position, in reference-word units.
    cursor_word: usize,
    /// How many sentences to search around the cursor.
    window_radius: usize,
    /// Number of consecutive failed matches (for ad-lib detection).
    miss_count: u32,
}

impl AlignmentEngine {
    /// Create a new alignment engine from script sentences.
    pub fn new(sentences: Vec<String>) -> Self {
        let mut words = Vec::new();
        let mut word_sentence = Vec::new();
        let mut word_in_sentence = Vec::new();
        let mut sentence_first_word = Vec::with_capacity(sentences.len());
        for (si, s) in sentences.iter().enumerate() {
            sentence_first_word.push(words.len());
            for (display_idx, raw_tok) in s.split_whitespace().enumerate() {
                for w in spoken_tokens_from_word(raw_tok) {
                    words.push(w);
                    word_sentence.push(si);
                    word_in_sentence.push(display_idx);
                }
            }
        }
        Self {
            sentence_count: sentences.len(),
            words,
            word_sentence,
            word_in_sentence,
            sentence_first_word,
            cursor_word: 0,
            window_radius: 15, // Search ±15 sentences (~30 sentence window)
            miss_count: 0,
        }
    }

    /// Get the current estimated position (sentence index).
    pub fn position(&self) -> usize {
        self.word_sentence
            .get(self.cursor_word)
            .copied()
            .unwrap_or(0)
    }

    /// Set the cursor position by sentence (e.g., manual navigation, or the
    /// tracker sliding the search window during partials).
    pub fn set_position(&mut self, sentence: usize) {
        let s = sentence.min(self.sentence_count.saturating_sub(1));
        let w = self.sentence_first_word.get(s).copied().unwrap_or(0);
        self.cursor_word = w.min(self.words.len().saturating_sub(1));
        self.miss_count = 0;
    }

    /// Narrow or widen the search window (sentences each side of the cursor).
    /// A tighter window suits live ASR following (prevents a spurious match far
    /// from the cursor); the wider default suits batch/chunk alignment.
    pub fn set_window_radius(&mut self, radius: usize) {
        self.window_radius = radius.max(1);
    }

    /// Align the recent recognized words against a bounded band of reference
    /// words around the cursor with a local, monotonic DP. Pure / non-mutating.
    /// Shared by `align` (which commits) and `peek` (which does not).
    fn search(&self, recognized: &str) -> Option<SearchHit> {
        if self.words.is_empty() {
            return None;
        }
        // Reference band: window_radius sentences each side of the cursor, in
        // words. Bounding the band is what makes a distant coincidence not even
        // a candidate.
        let cur_sent = self.position();
        let lo = cur_sent.saturating_sub(self.window_radius);
        let hi = (cur_sent + self.window_radius).min(self.sentence_count.saturating_sub(1));
        self.search_band(recognized, lo, hi, WORD_LOCALITY)
    }

    /// Align `recognized` against every sentence in `lo..=hi` (inclusive). The
    /// `locality` cost per word of distance from the cursor biases endpoint
    /// selection toward the cursor; the whole-script relocator passes 0.0.
    fn search_band(
        &self,
        recognized: &str,
        lo: usize,
        hi: usize,
        locality: f32,
    ) -> Option<SearchHit> {
        if self.words.is_empty() || lo > hi || hi >= self.sentence_count {
            return None;
        }
        let q_owned = normalize_spoken(recognized);
        let q: Vec<&str> = q_owned.iter().map(String::as_str).collect();
        if q.len() < 2 {
            // Need at least a two-word run to align reliably.
            return None;
        }
        let r_start = self.sentence_first_word[lo];
        let r_end = if hi + 1 < self.sentence_count {
            self.sentence_first_word[hi + 1]
        } else {
            self.words.len()
        };
        let r = &self.words[r_start..r_end];
        if r.is_empty() {
            return None;
        }

        let m = q.len();
        let n = r.len();
        // h = running score, mc = matched-word count, pl = path length (steps
        // since the last local restart) -- all for the best path to each cell.
        let mut h = vec![vec![0.0f32; n + 1]; m + 1];
        let mut mc = vec![vec![0usize; n + 1]; m + 1];
        let mut pl = vec![vec![0usize; n + 1]; m + 1];

        let cursor_local = self.cursor_word.saturating_sub(r_start) as isize;
        let mut best = 0.0f32; // raw score at the chosen endpoint
        let mut best_adj = f32::MIN; // locality-adjusted score used for selection
        let mut best_j = 0usize;
        let mut best_mc = 0usize;
        let mut best_pl = 0usize;

        for i in 1..=m {
            let filler = is_filler(q[i - 1]);
            for j in 1..=n {
                let rw = word_weight(&r[j - 1]);
                let sim = word_sim(q[i - 1], &r[j - 1]);
                let is_match = sim >= WORD_MATCH;
                let diag = h[i - 1][j - 1]
                    + if is_match {
                        sim * rw
                    } else {
                        MISMATCH_PENALTY
                    };
                // Extra spoken filler ("um", "uh") does not break a reading run.
                let up = h[i - 1][j] + if filler { 0.0 } else { GAP_PENALTY };
                let left = h[i][j - 1] + GAP_PENALTY; // skipped ref word (deletion)

                // Local alignment: a running score never drops below zero (a bad
                // stretch restarts the path rather than dragging it negative).
                let mut score = 0.0f32;
                let mut count = 0usize;
                let mut plen = 0usize;
                if diag > score {
                    score = diag;
                    count = mc[i - 1][j - 1] + usize::from(is_match);
                    plen = pl[i - 1][j - 1] + 1;
                }
                if up > score {
                    score = up;
                    count = mc[i - 1][j];
                    plen = pl[i - 1][j] + usize::from(!filler);
                }
                if left > score {
                    score = left;
                    count = mc[i][j - 1];
                    plen = pl[i][j - 1] + 1;
                }
                // Split words: the recognizer often hears one long word (a drug
                // name) as 2-3 short ones ("metro pro law" for "metoprolol"), or
                // two script words as one ("healthcare" for "health care"). Try
                // matching the joined run as a single step; it only fires for
                // long words, where a coincidence is unlikely.
                for k in 2..=MAX_SPLIT {
                    if i >= k && r[j - 1].len() >= SPLIT_MIN_LEN {
                        let joined: String = q[i - k..i].concat();
                        let ms = word_sim(&joined, &r[j - 1]);
                        if ms >= WORD_MATCH {
                            let cand = h[i - k][j - 1] + ms * rw;
                            if cand > score {
                                score = cand;
                                count = mc[i - k][j - 1] + 1;
                                plen = pl[i - k][j - 1] + 1;
                            }
                        }
                    }
                    if j >= k && q[i - 1].len() >= SPLIT_MIN_LEN {
                        let joined: String =
                            r[j - k..j].iter().map(String::as_str).collect::<String>();
                        let ms = word_sim(q[i - 1], &joined);
                        if ms >= WORD_MATCH {
                            let cand = h[i - 1][j - k] + ms;
                            if cand > score {
                                score = cand;
                                count = mc[i - 1][j - k] + 1;
                                plen = pl[i - 1][j - k] + 1;
                            }
                        }
                    }
                }
                h[i][j] = score;
                mc[i][j] = count;
                pl[i][j] = plen;

                // Track the best endpoint by a locality-adjusted score: the raw
                // run score minus a per-word distance cost from the cursor. A
                // phrase that repeats in the script (so a messy tail matches both
                // the near occurrence and a forward one) resolves to the one we're
                // actually at, unless the distant match is clearly stronger.
                if count > 0 {
                    let dist = (j as isize - cursor_local).unsigned_abs() as f32;
                    let adj = score - locality * dist;
                    if adj > best_adj + 1e-4 {
                        best_adj = adj;
                        best = score;
                        best_j = j;
                        best_mc = count;
                        best_pl = plen;
                    }
                }
            }
        }

        if best_mc == 0 || best_pl == 0 {
            // Evaluated, but nothing aligned: a real miss (ad-lib / off-script),
            // which must count toward ad-lib detection. This is distinct from
            // "couldn't evaluate" (too short / empty band) returned as None
            // above, which is not a miss.
            return Some(SearchHit {
                score: 0.0,
                end_word: self.cursor_word,
                sentence: self.position(),
                word_index: self.word_in_sentence.get(self.cursor_word).copied().unwrap_or(0),
                confidence: 0.0,
                matched: false,
                matched_words: 0,
            });
        }
        let end_word = r_start + best_j - 1;
        let sentence = self.word_sentence[end_word];
        let word_index = self.word_in_sentence[end_word];
        // Confidence = match density along the aligned path (1.0 = every step
        // was a matched word; lower when the run needed gaps to bridge).
        let confidence = (best_mc as f32 / best_pl as f32).clamp(0.0, 1.0);
        let matched = best_mc >= MIN_MATCH_WORDS && confidence >= COVERAGE_THRESHOLD;
        Some(SearchHit {
            score: best,
            end_word,
            sentence,
            word_index,
            confidence,
            matched,
            matched_words: best_mc,
        })
    }

    /// Search the WHOLE script (no window, no locality bias) for the best run
    /// matching `recognized`. Pure / non-mutating. Returns `None` when nothing
    /// aligns. Callers must apply their own (strict) acceptance bar: this exists
    /// so the tracker can recover from a real skip or jump back that lies
    /// outside the local band, not to steer the cursor on its own.
    pub fn locate_global(&self, recognized: &str) -> Option<GlobalHit> {
        let last = self.sentence_count.checked_sub(1)?;
        let hit = self.search_band(recognized, 0, last, 0.0)?;
        if hit.matched_words == 0 {
            return None;
        }
        // Repeated text: search again outside this passage (a couple of
        // sentences either side, so the same run isn't found twice) and flag a
        // rival that matches about as well.
        let s = hit.sentence;
        let before = if s >= REPEAT_GAP {
            self.search_band(recognized, 0, s - REPEAT_GAP, 0.0)
        } else {
            None
        };
        let after = if s + REPEAT_GAP <= last {
            self.search_band(recognized, s + REPEAT_GAP, last, 0.0)
        } else {
            None
        };
        let ambiguous = before
            .into_iter()
            .chain(after)
            .any(|r| r.matched_words > 0 && r.score >= REPEAT_SCORE_RATIO * hit.score);
        Some(GlobalHit {
            sentence: hit.sentence,
            end_word: hit.end_word,
            word_index: hit.word_index,
            matched_words: hit.matched_words,
            confidence: hit.confidence,
            ambiguous,
        })
    }

    /// Like [`Self::locate_global`] but only within the local window around the
    /// cursor (with the usual locality bias), reporting matched-word counts so a
    /// caller can compare its strength against another engine's hit.
    pub fn locate_local(&self, recognized: &str) -> Option<GlobalHit> {
        let hit = self.search(recognized)?;
        if hit.matched_words == 0 {
            return None;
        }
        Some(GlobalHit {
            sentence: hit.sentence,
            end_word: hit.end_word,
            word_index: hit.word_index,
            matched_words: hit.matched_words,
            confidence: hit.confidence,
            ambiguous: false,
        })
    }

    /// Reference-word index of the cursor (finer-grained than [`Self::position`]).
    pub fn cursor_word(&self) -> usize {
        self.cursor_word
    }

    /// Attempt to align recognized text and COMMIT: on a confident match the
    /// cursor advances (forward, or a small back-jump for re-reading) and
    /// miss-state resets; on a miss the miss counter increments (feeding ad-lib
    /// detection). Use this for stabilized / final hypotheses.
    pub fn align(&mut self, recognized: &str) -> AlignResult {
        let Some(hit) = self.search(recognized) else {
            return AlignResult {
                matched: false,
                position: self.position(),
                word_index: None,
                confidence: 0.0,
                ad_libbing: self.miss_count > 5,
            };
        };
        if hit.matched {
            let cur = self.position();
            // Advance forward, or allow a small backward jump (re-reading).
            if hit.sentence >= cur || cur - hit.sentence <= 3 {
                self.cursor_word = hit.end_word;
            }
            self.miss_count = 0;
            AlignResult {
                matched: true,
                position: hit.sentence,
                word_index: Some(hit.word_index),
                confidence: hit.confidence,
                ad_libbing: false,
            }
        } else {
            self.miss_count += 1;
            AlignResult {
                matched: false,
                position: self.position(),
                word_index: None,
                confidence: hit.confidence,
                ad_libbing: self.miss_count > 5,
            }
        }
    }

    /// Non-mutating alignment: compute the best match WITHOUT moving the cursor
    /// or touching miss-state. Use this for partial / volatile hypotheses so a
    /// revised-before-final recognition ("flicker") cannot commit a wrong jump.
    /// On a confident match `position` is the matched sentence; otherwise it
    /// stays at the current cursor.
    pub fn peek(&self, recognized: &str) -> AlignResult {
        match self.search(recognized) {
            Some(hit) if hit.matched => AlignResult {
                matched: true,
                position: hit.sentence,
                word_index: Some(hit.word_index),
                confidence: hit.confidence,
                ad_libbing: false,
            },
            Some(hit) => AlignResult {
                matched: false,
                position: self.position(),
                word_index: None,
                confidence: hit.confidence,
                ad_libbing: self.miss_count > 5,
            },
            None => AlignResult {
                matched: false,
                position: self.position(),
                word_index: None,
                confidence: 0.0,
                ad_libbing: self.miss_count > 5,
            },
        }
    }
}

/// Canonical key for common English homophones so ASR spellings that sound
/// identical ("to"/"too"/"two", "there"/"their", "for"/"four") match even when
/// they are too short for fuzzy/phonetic matching.
fn homophone_key(word: &str) -> &str {
    match word {
        "to" | "too" | "two" => "to",
        "for" | "four" | "fore" => "for",
        "there" | "their" => "there",
        "one" | "won" => "one",
        "eight" | "ate" => "eight",
        "zero" | "oh" | "o" => "zero",
        "by" | "buy" | "bye" => "by",
        "hear" | "here" => "hear",
        "know" | "no" => "know",
        "knew" | "new" => "knew",
        "right" | "write" | "rite" => "right",
        "see" | "sea" => "see",
        "be" | "bee" => "be",
        "our" | "hour" => "our",
        "weather" | "whether" => "weather",
        "where" | "wear" | "ware" => "where",
        "which" | "witch" => "which",
        "whole" | "hole" => "whole",
        "week" | "weak" => "week",
        "wait" | "weight" => "wait",
        "way" | "weigh" => "way",
        "would" | "wood" => "would",
        "threw" | "through" => "threw",
        "then" | "than" => "then",
        "peace" | "piece" => "peace",
        "plain" | "plane" => "plain",
        "principal" | "principle" => "principal",
        "break" | "brake" => "break",
        "son" | "sun" => "son",
        "some" | "sum" => "some",
        "sale" | "sail" => "sale",
        "scene" | "seen" => "scene",
        "site" | "sight" | "cite" => "site",
        "steal" | "steel" => "steal",
        "tail" | "tale" => "tail",
        "waste" | "waist" => "waste",
        "meet" | "meat" => "meet",
        "made" | "maid" => "made",
        "male" | "mail" => "male",
        "main" | "mane" => "main",
        "pair" | "pear" | "pare" => "pair",
        "passed" | "past" => "passed",
        "role" | "roll" => "role",
        "root" | "route" => "root",
        "affect" | "effect" => "affect",
        "accept" | "except" => "accept",
        "cell" | "sell" => "cell",
        "cent" | "sent" | "scent" => "cent",
        "dear" | "deer" => "dear",
        "fair" | "fare" => "fair",
        "flour" | "flower" => "flour",
        "great" | "grate" => "great",
        "heard" | "herd" => "heard",
        "higher" | "hire" => "higher",
        "knight" | "night" => "knight",
        "lead" | "led" => "lead",
        "lessen" | "lesson" => "lessen",
        "loan" | "lone" => "loan",
        "none" | "nun" => "none",
        "allowed" | "aloud" => "allowed",
        "bare" | "bear" => "bare",
        "board" | "bored" => "board",
        "capital" | "capitol" => "capital",
        "complement" | "compliment" => "complement",
        "course" | "coarse" => "course",
        "council" | "counsel" => "council",
        "die" | "dye" => "die",
        "find" | "fined" => "find",
        "guessed" | "guest" => "guessed",
        "key" | "quay" => "key",
        "need" | "knead" => "need",
        "not" | "knot" => "not",
        "pause" | "paws" => "pause",
        "poor" | "pour" => "poor",
        "real" | "reel" => "real",
        "sweet" | "suite" => "sweet",
        "stationary" | "stationery" => "stationary",
        "time" | "thyme" => "time",
        "toe" | "tow" => "toe",
        "wholly" | "holy" => "wholly",
        "ok" | "okay" => "ok",
        _ => word,
    }
}

/// Spoken hesitation fillers ignored during alignment so saying "um" mid-line
/// does not break a matching run.
fn is_filler(word: &str) -> bool {
    matches!(
        word,
        "um" | "uh" | "uhm" | "er" | "erm" | "ah" | "hm" | "hmm" | "mm"
    )
}

/// High-frequency function words count half as much as content words so
/// coincidental overlap on "and / the / to / you" never outweighs real
/// domain vocabulary.
fn word_weight(word: &str) -> f32 {
    if is_filler(word)
        || matches!(
            word,
            "a" | "an"
                | "and"
                | "are"
                | "as"
                | "at"
                | "be"
                | "but"
                | "by"
                | "do"
                | "for"
                | "from"
                | "had"
                | "has"
                | "have"
                | "he"
                | "her"
                | "his"
                | "i"
                | "if"
                | "in"
                | "is"
                | "it"
                | "its"
                | "me"
                | "my"
                | "no"
                | "not"
                | "of"
                | "on"
                | "or"
                | "our"
                | "she"
                | "so"
                | "that"
                | "the"
                | "their"
                | "them"
                | "then"
                | "there"
                | "they"
                | "this"
                | "to"
                | "was"
                | "we"
                | "were"
                | "what"
                | "will"
                | "with"
                | "you"
                | "your"
        )
    {
        0.5
    } else {
        1.0
    }
}

/// Per-word similarity for alignment. Exact (normalized) words and homophones
/// score 1.0; short words (<=3 chars) otherwise match ONLY exactly, to avoid
/// "the"~"she" style bigram coincidences; longer words fuzzy-match via
/// character-bigram Dice so ASR errors and plurals still align.
pub(crate) fn word_sim(a: &str, b: &str) -> f32 {
    if a == b || homophone_key(a) == homophone_key(b) {
        return 1.0;
    }
    // Numbers and digit-bearing units/identifiers must agree exactly. Fuzzy
    // spelling is useful for a misheard name, but would also accept 1000 as
    // 10000, or 20mg as 200mg, which are materially different instructions.
    if a.chars().any(char::is_numeric) || b.chars().any(char::is_numeric) {
        return 0.0;
    }
    if a.len() <= 3 || b.len() <= 3 {
        return 0.0;
    }
    let ab = bigrams(a);
    let spelled = bigram_similarity(&ab, b);
    if spelled >= WORD_MATCH || a.len() < PHONETIC_MIN_LEN || b.len() < PHONETIC_MIN_LEN {
        return spelled;
    }
    // Sound-alike fallback: the recognizer often spells a drug name the way it
    // sounds ("metro pro law" joined -> "metroprolaw" for "metoprolol"). Compare
    // consonant skeletons; the FDA's POCA drug-name tool uses the same idea.
    let (ka, kb) = (phonetic_key(a), phonetic_key(b));
    if ka.len() < 4 || kb.len() < 4 {
        return spelled;
    }
    if key_similarity(&ka, &kb) >= PHONETIC_MATCH {
        PHONETIC_SCORE.max(spelled)
    } else {
        spelled
    }
}

/// A compact sound key: a consonant skeleton with common English spelling
/// variants folded together (ph->f, ck/q/c(hard)->k, soft c/z->s, x->ks,
/// silent gh dropped), vowels and w/h/y dropped after the first letter, and
/// doubled letters collapsed. Deliberately simple (Metaphone-flavoured); it only
/// needs to make ASR spellings of the same spoken word land close together.
pub(crate) fn phonetic_key(word: &str) -> String {
    let w: Vec<char> = word
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let mut out: Vec<char> = Vec::with_capacity(w.len());
    let mut i = 0;
    while i < w.len() {
        let c = w[i];
        let next = w.get(i + 1).copied();
        let mapped: Option<char> = match c {
            'p' if next == Some('h') => {
                i += 1;
                Some('f')
            }
            'g' if next == Some('h') => {
                i += 1;
                None
            }
            'c' if next == Some('k') => {
                i += 1;
                Some('k')
            }
            'c' if matches!(next, Some('e' | 'i' | 'y')) => Some('s'),
            'c' | 'q' => Some('k'),
            'z' => Some('s'),
            'x' => {
                if out.last() != Some(&'k') {
                    out.push('k');
                }
                Some('s')
            }
            'a' | 'e' | 'i' | 'o' | 'u' | 'w' | 'h' | 'y' => {
                if out.is_empty() {
                    Some(c)
                } else {
                    None
                }
            }
            _ => Some(c),
        };
        if let Some(m) = mapped {
            if out.last() != Some(&m) {
                out.push(m);
            }
        }
        i += 1;
    }
    out.into_iter().collect()
}

/// Normalized edit-distance similarity (1.0 = identical) of two short keys.
fn key_similarity(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let longest = a.len().max(b.len());
    if longest == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let sub = prev[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    1.0 - prev[b.len()] as f32 / longest as f32
}

/// Normalize text for comparison: lowercase, strip punctuation, collapse whitespace.
pub(crate) fn normalize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Expand text into canonical spoken words for alignment: numbers, decimals,
/// currencies, percentages, ordinals, years, and common abbreviations/dosage
/// units ("20 mg" -> ["twenty", "milligrams"], "$10.50" -> ["ten", "dollars",
/// "fifty", "cents"], "Dr." -> ["doctor"]). Both the script and ASR text pass
/// through this so written and spoken forms align identically.
pub(crate) fn normalize_spoken(text: &str) -> Vec<String> {
    text.split_whitespace()
        .flat_map(spoken_tokens_from_word)
        .collect()
}

fn spoken_tokens_from_word(raw: &str) -> Vec<String> {
    let trimmed = raw.trim_matches(|c: char| {
        !c.is_alphanumeric() && !matches!(c, '$' | '£' | '€' | '%' | '&')
    });
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed == "&" {
        return vec!["and".to_string()];
    }

    // Check for leading currency symbol and trailing percent sign.
    let mut chars = trimmed.chars();
    let currency = match chars.next() {
        Some('$') => Some("dollars"),
        Some('£') => Some("pounds"),
        Some('€') => Some("euros"),
        _ => None,
    };
    let rest = if currency.is_some() {
        chars.as_str()
    } else {
        trimmed
    };
    let (rest, has_percent) = match rest.strip_suffix('%') {
        Some(r) => (r, true),
        None => (rest, false),
    };

    // Fast path: pure numeric (with optional commas, decimal, ordinal/decade suffix, or attached unit like "20mg").
    if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        if let Some(expanded) = expand_numeric_token(rest, currency, has_percent) {
            return expanded;
        }
    }

    // General text token: split on non-alphanumeric (matching `normalize`) and
    // expand common spoken abbreviations and dosage units.
    let mut out = Vec::new();
    for part in rest
        .split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if lower.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            if let Some(expanded) = expand_numeric_token(&lower, None, false) {
                out.extend(expanded);
                continue;
            }
        }
        out.push(expand_abbreviation(&lower).to_string());
    }
    if has_percent {
        out.push("percent".to_string());
    }
    if let Some(curr) = currency {
        out.push(curr.to_string());
    }
    out
}

fn expand_abbreviation(word: &str) -> &str {
    match word {
        "dr" => "doctor",
        "mr" => "mister",
        "mrs" => "missus",
        "vs" => "versus",
        "mg" => "milligrams",
        "mcg" => "micrograms",
        "ml" => "milliliters",
        _ => word,
    }
}

fn expand_numeric_token(
    token: &str,
    currency: Option<&str>,
    has_percent: bool,
) -> Option<Vec<String>> {
    // Parse: digits (with commas), optional ".digits", optional trailing letters.
    let bytes = token.as_bytes();
    let mut i = 0;
    let mut whole_digits = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            whole_digits.push(b as char);
            i += 1;
        } else if b == b',' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            i += 1;
        } else {
            break;
        }
    }
    if whole_digits.is_empty() {
        return None;
    }

    let mut dec_digits = String::new();
    if i < bytes.len() && bytes[i] == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()
    {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            dec_digits.push(bytes[i] as char);
            i += 1;
        }
    }

    let suffix = token[i..].to_ascii_lowercase();
    // Only accept clean suffixes (empty, ordinal, decade 's', or known dosage units).
    let is_ordinal = matches!(suffix.as_str(), "st" | "nd" | "rd" | "th");
    let is_plural = suffix == "s";
    let unit_suffix = match suffix.as_str() {
        "mg" => Some("milligrams"),
        "mcg" => Some("micrograms"),
        "ml" => Some("milliliters"),
        "g" => Some("grams"),
        "kg" => Some("kilograms"),
        "lb" | "lbs" => Some("pounds"),
        "oz" => Some("ounces"),
        "min" | "mins" => Some("minutes"),
        "hr" | "hrs" => Some("hours"),
        _ => None,
    };
    if !suffix.is_empty() && !is_ordinal && !is_plural && unit_suffix.is_none() {
        return None;
    }

    // Very long numbers or leading-zero codes (e.g. "007", "05"): digit-by-digit.
    if whole_digits.len() > 12 || (whole_digits.len() > 1 && whole_digits.starts_with('0')) {
        let mut out: Vec<String> = whole_digits
            .chars()
            .map(|c| digit_word(c).to_string())
            .collect();
        if let Some(u) = unit_suffix {
            out.push(u.to_string());
        }
        return Some(out);
    }

    let n: u64 = whole_digits.parse().ok()?;
    let mut out = if dec_digits.is_empty()
        && currency.is_none()
        && !has_percent
        && unit_suffix.is_none()
        && !is_ordinal
        && ((1900..=1999).contains(&n) || (2010..=2099).contains(&n))
    {
        // Spoken year: "1999" -> "nineteen ninety nine", "2026" -> "twenty twenty six".
        let hi = n / 100;
        let lo = n % 100;
        let mut v = cardinal(hi);
        if lo == 0 {
            v.push("hundred".to_string());
        } else if lo < 10 {
            v.push("oh".to_string());
            v.extend(cardinal(lo));
        } else {
            v.extend(cardinal(lo));
        }
        v
    } else {
        cardinal(n)
    };

    if !dec_digits.is_empty() {
        if let Some(curr) = currency {
            out.push(curr.to_string());
            if dec_digits.len() == 2 {
                if let Ok(cents) = dec_digits.parse::<u64>() {
                    if cents > 0 {
                        out.extend(cardinal(cents));
                        out.push("cents".to_string());
                    }
                }
            } else {
                out.push("point".to_string());
                out.extend(dec_digits.chars().map(|c| digit_word(c).to_string()));
            }
            return Some(out);
        }
        out.push("point".to_string());
        out.extend(dec_digits.chars().map(|c| digit_word(c).to_string()));
    } else if is_ordinal {
        if let Some(last) = out.last_mut() {
            *last = to_ordinal(last);
        }
    } else if is_plural {
        if let Some(last) = out.last_mut() {
            *last = to_plural(last);
        }
    }

    if has_percent {
        out.push("percent".to_string());
    }
    if let Some(curr) = currency {
        out.push(curr.to_string());
    }
    if let Some(u) = unit_suffix {
        out.push(u.to_string());
    }
    Some(out)
}

fn digit_word(c: char) -> &'static str {
    match c {
        '0' => "zero",
        '1' => "one",
        '2' => "two",
        '3' => "three",
        '4' => "four",
        '5' => "five",
        '6' => "six",
        '7' => "seven",
        '8' => "eight",
        '9' => "nine",
        _ => "",
    }
}

fn cardinal(n: u64) -> Vec<String> {
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    for (size, name) in [
        (1_000_000_000u64, "billion"),
        (1_000_000, "million"),
        (1_000, "thousand"),
        (100, "hundred"),
    ] {
        if n >= size {
            let mut out = cardinal(n / size);
            out.push(name.to_string());
            if !n.is_multiple_of(size) {
                out.extend(cardinal(n % size));
            }
            return out;
        }
    }
    if n < 20 {
        return vec![ONES[n as usize].to_string()];
    }
    let mut out = vec![TENS[(n / 10) as usize].to_string()];
    if !n.is_multiple_of(10) {
        out.push(ONES[(n % 10) as usize].to_string());
    }
    out
}

fn to_ordinal(word: &str) -> String {
    match word {
        "one" => "first".to_string(),
        "two" => "second".to_string(),
        "three" => "third".to_string(),
        "five" => "fifth".to_string(),
        "eight" => "eighth".to_string(),
        "nine" => "ninth".to_string(),
        "twelve" => "twelfth".to_string(),
        w if w.ends_with('y') => format!("{}ieth", &w[..w.len() - 1]),
        w => format!("{w}th"),
    }
}

fn to_plural(word: &str) -> String {
    if let Some(stem) = word.strip_suffix('y') {
        format!("{stem}ies")
    } else {
        format!("{word}s")
    }
}

/// Extract character bigrams from text.
fn bigrams(text: &str) -> Vec<[u8; 2]> {
    let bytes = text.as_bytes();
    if bytes.len() < 2 {
        return Vec::new();
    }
    bytes.windows(2).map(|w| [w[0], w[1]]).collect()
}

/// Compute bigram similarity between recognized text bigrams and a reference
/// string. Returns 0.0–1.0 (Dice coefficient of bigram sets).
fn bigram_similarity(rec_bigrams: &[[u8; 2]], reference: &str) -> f32 {
    let ref_normalized = normalize(reference);
    let ref_bigrams = bigrams(&ref_normalized);

    if rec_bigrams.is_empty() || ref_bigrams.is_empty() {
        return 0.0;
    }

    let mut matches = 0u32;
    let mut used = vec![false; ref_bigrams.len()];

    for rb in rec_bigrams {
        for (j, refb) in ref_bigrams.iter().enumerate() {
            if !used[j] && rb == refb {
                matches += 1;
                used[j] = true;
                break;
            }
        }
    }

    // Dice coefficient
    2.0 * matches as f32 / (rec_bigrams.len() + ref_bigrams.len()) as f32
}

/// Minimum bigram-Dice similarity for a confident match. Used by callers that
/// score whole strings outside an [`AlignmentEngine`] (e.g. choosing among
/// branch options, return-to-main detection), where a single Dice score over
/// the full option text is the right tool.
pub const MATCH_THRESHOLD: f32 = 0.35;

/// Bigram-Dice similarity (0.0-1.0) between recognized text and a reference
/// string, applying the same normalization the engine uses. A standalone scorer
/// for one-off whole-string comparisons (branch-option selection, return-to-main
/// detection) that do not warrant a full windowed [`AlignmentEngine`] pass.
pub fn similarity(recognized: &str, reference: &str) -> f32 {
    let normalized = normalize(recognized);
    let rec_bigrams = bigrams(&normalized);
    bigram_similarity(&rec_bigrams, reference)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_tokens_are_never_fuzzy_matches() {
        for (left, right) in [("1000", "10000"), ("20mg", "200mg"), ("b120", "b1200")] {
            assert_eq!(word_sim(left, right), 0.0);
            assert_eq!(word_sim(right, left), 0.0);
        }
        assert_eq!(word_sim("1000", "1000"), 1.0);
        assert_eq!(word_sim("20mg", "20mg"), 1.0);
    }

    fn make_engine() -> AlignmentEngine {
        let sentences = vec![
            "hi thanks for meeting with me today".into(),
            "my goal is simple to make sure every medication youre taking is safe".into(),
            "ill walk you through everything step by step".into(),
            "i understand youve been feeling dizzy lately".into(),
            "does that sound helpful to you".into(),
            "let me walk you through exactly what i see happening".into(),
            "you are currently taking warfarin and metformin".into(),
            "does this make sense so far".into(),
        ];
        AlignmentEngine::new(sentences)
    }

    #[test]
    fn exact_match() {
        let mut eng = make_engine();
        let r = eng.align("Hi, thanks for meeting with me today.");
        assert!(r.matched, "should match first sentence");
        assert_eq!(r.position, 0);
        assert!(r.confidence > 0.5);
    }

    #[test]
    fn fuzzy_match_with_whisper_errors() {
        let mut eng = make_engine();
        // Whisper might produce slightly different text
        let r = eng.align("hi thanks for meeting me today my goal is simple");
        assert!(r.matched, "should fuzzy match despite whisper errors");
        assert!(r.position <= 1, "should be near the start");
    }

    #[test]
    fn match_advances_cursor() {
        let mut eng = make_engine();
        // Match first sentence
        eng.align("hi thanks for meeting with me today");
        assert_eq!(eng.position(), 0);

        // Match later sentence — cursor should advance
        let r = eng.align("you are currently taking warfarin and metformin");
        assert!(r.matched);
        assert_eq!(r.position, 6);
        assert_eq!(eng.position(), 6);
    }

    #[test]
    fn peek_does_not_move_cursor() {
        let mut eng = make_engine();
        eng.align("hi thanks for meeting with me today");
        assert_eq!(eng.position(), 0);
        // Peeking a later sentence reports the match but must not advance.
        let r = eng.peek("you are currently taking warfarin and metformin");
        assert!(r.matched);
        assert_eq!(r.position, 6);
        assert_eq!(eng.position(), 0, "peek must not move the committed cursor");
    }

    #[test]
    fn word_level_matches_fragment_on_the_true_long_sentence() {
        // Real regression from a recorded read. While reading the long sentence
        // at idx 3, the recognizer re-segmented to the short fragment "between
        // your supplements that". The OLD char-bigram matcher scored that
        // fragment HIGHER on a coincidental short sentence 3 lines down (idx 6,
        // ~0.354) than on the true long sentence that literally contains those
        // words (idx 3, ~0.280), so the cursor jumped +3 and stuck. Word-level
        // alignment matches the actual words (between/your ... supplements/that,
        // bridging the intervening reference words as a gap), so it lands on the
        // TRUE sentence, not the coincidence.
        let sentences = vec![
            "hi thanks for meeting with me today".into(),
            "it sounds like these symptoms have been really worrying you".into(),
            "and to be completely honest they caught my attention right away".into(),
            "ive reviewed your profile and found a few critical things going on between your prescriptions and your supplements that we need to handle today to keep you safe".into(),
            "ive flagged this so im fixing it by putting together a clear simple plan".into(),
            "i know this can feel like a lot thats why im here to guide you through it".into(),
            "let me walk you through exactly what i see happening".into(),
            "the most urgent thing i found today relates to your symptoms".into(),
        ];
        let mut eng = AlignmentEngine::new(sentences);
        eng.set_window_radius(10);
        eng.set_position(3);
        let r = eng.peek("between your supplements that");
        assert!(r.matched, "fragment should match the true sentence");
        assert_eq!(
            r.position, 3,
            "must land on the true sentence, not jump ahead"
        );
    }

    #[test]
    fn repeated_phrase_does_not_jump_to_a_forward_occurrence() {
        // "st johns wort" recurs: once in the supplements list being read, then
        // again when it's discussed later. A messy ASR tail containing the
        // repeated phrase must resolve to the NEAR occurrence, not jump forward
        // to the later mention. Regression for the "both garlic extract" +4 jump
        // (recording3): word-level alignment matched the forward "...taking St.
        // John's Wort" as well as the near one, and the forward occurrence won
        // until the locality bias was added.
        let sentences = vec![
            "let me explain how this works".into(),
            "you are currently taking garlic extract ginkgo biloba and st johns wort".into(),
            "both garlic extract and ginkgo biloba have a strong blood thinning effect".into(),
            "when you combine them with your warfarin it doubles up that effect".into(),
            "this makes your blood much too thin which is dangerous".into(),
            "it is a major safety red flag".into(),
            "but on the other hand you are also taking st johns wort".into(),
            "st johns wort actually does the exact opposite".into(),
        ];
        let mut eng = AlignmentEngine::new(sentences);
        eng.set_window_radius(10);
        eng.set_position(1); // reading the supplements list
        let r = eng.peek("taking garlic extract st johns wort st johns");
        assert!(
            r.position <= 2,
            "jumped forward to the repeated phrase at idx {}",
            r.position
        );
    }

    #[test]
    fn peek_then_align_commits() {
        let mut eng = make_engine();
        let p = eng.peek("you are currently taking warfarin and metformin");
        assert!(p.matched);
        assert_eq!(eng.position(), 0, "peek leaves the cursor put");
        let a = eng.align("you are currently taking warfarin and metformin");
        assert!(a.matched);
        assert_eq!(eng.position(), 6, "align commits the move");
    }

    #[test]
    fn no_match_for_adlib() {
        let mut eng = make_engine();
        // Use text with zero overlap with pharmacy script vocabulary
        let r =
            eng.align("jupyter notebook crashed during pytorch backpropagation gradient descent");
        assert!(
            !r.matched,
            "unrelated tech text should not match pharmacy script, confidence: {}",
            r.confidence
        );
    }

    #[test]
    fn ad_lib_detection_after_many_misses() {
        let mut eng = make_engine();
        let gibberish = [
            "kubernetes pod crashed during horizontal autoscaling",
            "webpack bundle optimization tree shaking configuration",
            "postgresql vacuum autovacuum bloat index fragmentation",
            "docker container orchestration swarm cluster deployment",
            "terraform provider plugin registry configuration syntax",
            "rustfmt clippy cargo workspace dependency resolution",
        ];
        for g in &gibberish {
            eng.align(g);
        }
        let r = eng.align("nginx reverse proxy upstream timeout configuration");
        assert!(r.ad_libbing, "should detect ad-libbing after many misses");
    }

    #[test]
    fn short_text_no_match() {
        let mut eng = make_engine();
        let r = eng.align("hi");
        assert!(!r.matched, "too short to match");
    }

    #[test]
    fn normalize_strips_punctuation() {
        assert_eq!(normalize("Hello, World!"), "hello world");
        assert_eq!(
            normalize("You're taking Warfarin."),
            "you re taking warfarin"
        );
    }

    #[test]
    fn bigram_similarity_identical() {
        let bg = bigrams("hello world");
        let score = bigram_similarity(&bg, "hello world");
        assert!(
            (score - 1.0).abs() < 0.01,
            "identical text should score ~1.0, got {}",
            score
        );
    }

    #[test]
    fn bigram_similarity_different() {
        let bg = bigrams("hello world");
        let score = bigram_similarity(&bg, "goodbye universe");
        assert!(
            score < 0.3,
            "different text should score low, got {}",
            score
        );
    }

    #[test]
    fn similarity_helper_matches_and_separates() {
        // A near-exact read clears the threshold; the other option does not, and
        // the matching option scores strictly higher (margin for selection).
        let yes = similarity(
            "great lets discuss your concerns",
            "great lets discuss your concerns in detail",
        );
        let no = similarity(
            "great lets discuss your concerns",
            "okay then lets keep moving along",
        );
        assert!(
            yes >= MATCH_THRESHOLD,
            "matching option should clear bar: {yes}"
        );
        assert!(
            yes > no,
            "matching option must beat the other: {yes} vs {no}"
        );
    }

    #[test]
    fn phonetic_keys_fold_spelling_variants() {
        assert_eq!(phonetic_key("metoprolol"), phonetic_key("metoprolol"));
        assert_eq!(phonetic_key("phosphate"), phonetic_key("fosfate"));
        assert!(
            key_similarity(&phonetic_key("metoprolol"), &phonetic_key("metroprolaw"))
                >= PHONETIC_MATCH
        );
        // Short / unrelated words stay apart.
        assert!(word_sim("the", "she") < WORD_MATCH);
        assert!(word_sim("warfarin", "morning") < WORD_MATCH);
    }

    #[test]
    fn split_drug_name_still_aligns() {
        // The recognizer hears "metoprolol" as three short words. Joined, they
        // sound like the script word, so the run still aligns on sentence 1.
        let sentences = vec![
            "lets start with your heart medication".into(),
            "you take metoprolol every morning with breakfast".into(),
            "it keeps your heart rate steady".into(),
        ];
        let eng = AlignmentEngine::new(sentences);
        let r = eng.peek("you take metro pro law every morning");
        assert!(r.matched, "split drug name should align");
        assert_eq!(r.position, 1);
    }

    #[test]
    fn joined_words_align_to_two_script_words() {
        let sentences = vec![
            "talk to your health care provider first".into(),
            "then we will review the plan".into(),
        ];
        let eng = AlignmentEngine::new(sentences);
        let r = eng.peek("talk to your healthcare provider");
        assert!(r.matched);
        assert_eq!(r.position, 0);
    }

    #[test]
    fn locate_global_finds_a_far_passage_outside_the_band() {
        let mut sentences: Vec<String> = (0..40)
            .map(|i| format!("filler sentence number {i} about nothing in particular"))
            .collect();
        sentences[33] = "your pharmacist will call the prescriber about the interaction".into();
        let mut eng = AlignmentEngine::new(sentences);
        eng.set_window_radius(5);
        let text = "your pharmacist will call the prescriber about";
        assert!(!eng.peek(text).matched, "outside the local band");
        let g = eng.locate_global(text).expect("global hit");
        assert_eq!(g.sentence, 33);
        assert!(g.matched_words >= 6);
    }

    #[test]
    fn spoken_numbers_dosages_and_currencies_align() {
        let sentences = vec![
            "Take 20mg of lisinopril once daily with water.".into(),
            "Your copay drops from $45.50 to $10, saving 78% on your 1st refill in 2026.".into(),
            "Dr. Smith recommends 2.5 ml before bed.".into(),
        ];
        let mut eng = AlignmentEngine::new(sentences);

        let r0 = eng.align("take twenty milligrams of lisinopril once daily");
        assert!(r0.matched, "dosage should align");
        assert_eq!(r0.position, 0);
        assert_eq!(r0.word_index, Some(5)); // "daily" is index 5 (0:Take 1:20mg 2:of 3:lisinopril 4:once 5:daily)

        let r1 = eng.align(
            "your copay drops from forty five dollars fifty cents to ten dollars saving seventy eight percent on your first refill in twenty twenty six",
        );
        assert!(r1.matched, "currency, percent, ordinal, and year should align");
        assert_eq!(r1.position, 1);

        let r2 = eng.align("doctor smith recommends two point five milliliters before bed");
        assert!(r2.matched, "abbreviation and decimal dosage should align");
        assert_eq!(r2.position, 2);
    }

    #[test]
    fn homophones_and_fillers_do_not_break_alignment() {
        let sentences = vec![
            "We need to wait two weeks before we see their results.".into(),
            "That gives us a clear picture.".into(),
        ];
        let eng = AlignmentEngine::new(sentences);
        let r = eng.peek("we need um too weight to weak before we sea there results");
        assert!(r.matched, "homophones and fillers should still align cleanly");
        assert_eq!(r.position, 0);
        assert_eq!(r.word_index, Some(10)); // "results." is display token 10
    }

    #[test]
    fn word_index_tracks_progress_within_sentence() {
        let sentences = vec![
            "Hello Jane thanks for meeting with me today about your prescriptions.".into(),
        ];
        let eng = AlignmentEngine::new(sentences);
        let r1 = eng.peek("hello jane thanks for");
        assert!(r1.matched);
        assert_eq!(r1.word_index, Some(3));

        let r2 = eng.peek("thanks for meeting with me today");
        assert!(r2.matched);
        assert_eq!(r2.word_index, Some(7));
    }
}
