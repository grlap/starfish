import Std

/-!
# SkipList tower-quiescence arbitration

The ordinary node starts with `linked_height = 0`. The inserter executes one
`swap(height)` after its linking loop stops; the winner of the level-0 mark
executes one `fetch_or(0x40)`. These are distinct atomic steps, ordered by the
single word's modification order. This file checks arbitration, not the Rust
memory model or allocation/reclamation semantics.
-/

namespace Starfish.SkipList

inductive Owner where
  | inserter | deleter
  deriving DecidableEq, Repr

inductive HandshakeWord where
  | building | pending | finished | finishedPending
  deriving DecidableEq, Repr

def HandshakeWord.hasPending : HandshakeWord → Bool
  | .pending | .finishedPending => true
  | _ => false

def HandshakeWord.setPending : HandshakeWord → HandshakeWord
  | .building | .pending => .pending
  | .finished | .finishedPending => .finishedPending

structure Handshake where
  word : HandshakeWord := .building
  finished : Bool := false
  notified : Bool := false
  claims : List Owner := []
  deriving DecidableEq, Repr

def finish (h : Handshake) : Handshake :=
  { h with
    word := .finished
    finished := true
    claims := if h.word.hasPending then .inserter :: h.claims else h.claims }

def notify (h : Handshake) : Handshake :=
  { h with
    word := h.word.setPending
    notified := true
    claims := if h.word = .finished then .deleter :: h.claims else h.claims }

inductive HandshakeStep : Handshake → Handshake → Prop where
  | finish (h) (once : h.finished = false) : HandshakeStep h (finish h)
  | notify (h) (once : h.notified = false) : HandshakeStep h (notify h)

/-- Exact reachable states, including the differing final word in the two
orders. `swap` clears a previously set pending bit; it does not OR in height. -/
def HandshakeValid (h : Handshake) : Prop :=
  h = {} ∨
  h = ⟨.finished, true, false, []⟩ ∨
  h = ⟨.pending, false, true, []⟩ ∨
  h = ⟨.finished, true, true, [.inserter]⟩ ∨
  h = ⟨.finishedPending, true, true, [.deleter]⟩

theorem handshake_step_valid {h h'} (step : HandshakeStep h h') (valid : HandshakeValid h) :
    HandshakeValid h' := by
  rcases valid with rfl | rfl | rfl | rfl | rfl <;>
    cases step <;> simp_all [HandshakeValid, finish, notify,
      HandshakeWord.hasPending, HandshakeWord.setPending]

theorem handshake_at_most_one {h} (valid : HandshakeValid h) : h.claims.length ≤ 1 := by
  rcases valid with rfl | rfl | rfl | rfl | rfl <;> decide

theorem handshake_owner_quiescent {h owner} (valid : HandshakeValid h) (claim : owner ∈ h.claims) :
    h.finished = true ∧ h.notified = true := by
  rcases valid with rfl | rfl | rfl | rfl | rfl <;> simp_all

theorem handshake_both_exactly_one {h} (valid : HandshakeValid h)
    (finished : h.finished = true) (notified : h.notified = true) :
    ∃ owner, h.claims = [owner] := by
  rcases valid with rfl | rfl | rfl | rfl | rfl <;> simp_all

theorem notify_then_finish : finish (notify {}) =
    ⟨.finished, true, true, [.inserter]⟩ := rfl

theorem finish_then_notify : notify (finish {}) =
    ⟨.finishedPending, true, true, [.deleter]⟩ := rfl

/-- Literal byte representation of the four abstract word states. -/
def encodeWord (height : UInt8) : HandshakeWord → UInt8
  | .building => 0
  | .pending => 0x40
  | .finished => height
  | .finishedPending => height ||| 0x40

set_option maxRecDepth 4096 in
set_option maxHeartbeats 1000000 in
-- Kernel reduction covers all 32 source-supported nonzero heights and all words.
theorem byte_encoding : ∀ n : Fin 32,
    let height := UInt8.ofNat (n.val + 1)
    ∀ w ∈ [HandshakeWord.building, .pending, .finished, .finishedPending],
      ((encodeWord height w &&& 0x40) != 0) = w.hasPending ∧
      (encodeWord height w == height) = (w == .finished) ∧
      (encodeWord height w ||| 0x40) = encodeWord height w.setPending := by
  decide

inductive HandshakeRun : Handshake → Handshake → Prop where
  | done (h) : HandshakeRun h h
  | next {h mid last} (step : HandshakeStep h mid) (rest : HandshakeRun mid last) :
      HandshakeRun h last

theorem handshake_run_valid {h last} (run : HandshakeRun h last) (valid : HandshakeValid h) :
    HandshakeValid last := by
  induction run with
  | done => exact valid
  | next step rest ih => exact ih (handshake_step_valid step valid)

theorem handshake_from_initial {last} (run : HandshakeRun {} last) :
    last.claims.length ≤ 1 ∧
    (∀ owner ∈ last.claims, last.finished = true ∧ last.notified = true) ∧
    (last.finished = true → last.notified = true → ∃ owner, last.claims = [owner]) := by
  have valid := handshake_run_valid run (Or.inl rfl)
  exact ⟨handshake_at_most_one valid, fun _ hm => handshake_owner_quiescent valid hm,
    handshake_both_exactly_one valid⟩

end Starfish.SkipList
