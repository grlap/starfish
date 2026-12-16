import Starfish
import Lean

/-!
Print the kernel dependencies of the exported proof families. These should
contain only standard Lean logical axioms, never `sorryAx` or project axioms.
Run `lake env lean Audit.lean` after `lake build`.
-/

#print axioms Starfish.SortedList.mem_insert
#print axioms Starfish.SortedList.mem_erase
#print axioms Starfish.SortedList.ordered_insert
#print axioms Starfish.SortedList.ordered_erase
#print axioms Starfish.SortedList.ordered_nodup
#print axioms Starfish.SortedList.insert_idempotent
#print axioms Starfish.SortedList.erase_idempotent
#print axioms Starfish.SortedList.run_invariant
#print axioms Starfish.SortedList.unlink_marked
#print axioms Starfish.SortedList.live_mark
#print axioms Starfish.SortedList.live_sweep
#print axioms Starfish.SortedList.mark_preserves_order
#print axioms Starfish.SortedList.sweep_preserves_order
#print axioms Starfish.SortedList.two_phase_delete
#print axioms Starfish.SortedList.sweep_idempotent

#print axioms Starfish.SortedList.CAS.cas_success
#print axioms Starfish.SortedList.CAS.failed_cas_preserves_heap
#print axioms Starfish.SortedList.CAS.frozen_predecessor_rejects_cas
#print axioms Starfish.SortedList.CAS.insert_is_cas
#print axioms Starfish.SortedList.CAS.mark_is_cas
#print axioms Starfish.SortedList.CAS.unlink_is_cas
#print axioms Starfish.SortedList.CAS.update_is_cas
#print axioms Starfish.SortedList.CAS.represents_unique
#print axioms Starfish.SortedList.CAS.represents_nodup
#print axioms Starfish.SortedList.CAS.step_represents
#print axioms Starfish.SortedList.CAS.step_refines
#print axioms Starfish.SortedList.CAS.execution_refines
#print axioms Starfish.SortedList.CAS.reachable_iff_mem
#print axioms Starfish.SortedList.CAS.unlinked_unreachable
#print axioms Starfish.SortedList.CAS.unlink_keeps_victim_record
#print axioms Starfish.SortedList.CAS.execution_from_empty

#print axioms Starfish.SortedList.CAS.execution_preserves
#print axioms Starfish.SortedList.CAS.execution_liveComplete
#print axioms Starfish.SortedList.CAS.matching_window
#print axioms Starfish.SortedList.CAS.validated_insert
#print axioms Starfish.SortedList.CAS.validated_mark
#print axioms Starfish.SortedList.CAS.validated_update
#print axioms Starfish.SortedList.CAS.marked_allocation_has_no_second_winner
#print axioms Starfish.SortedList.CAS.physicalExecution_from_empty
#print axioms Starfish.SortedList.CAS.execution_closed
#print axioms Starfish.SortedList.CAS.help_step
#print axioms Starfish.SortedList.CAS.search_tick_enabled
#print axioms Starfish.SortedList.CAS.search_run_safe
#print axioms Starfish.SortedList.CAS.search_run_never_faults
#print axioms Starfish.SortedList.CAS.found_insert_safe
#print axioms Starfish.SortedList.CAS.execution_paths_to_retained
#print axioms Starfish.SortedList.CAS.null_after_saved_edge_unreachable
#print axioms Starfish.SortedList.CAS.physicalExecution_heapOrder
#print axioms Starfish.SortedList.CAS.greater_after_saved_edge_unreachable
#print axioms Starfish.SortedList.CAS.step_keyPath
#print axioms Starfish.SortedList.CAS.search_absence_witness
#print axioms Starfish.SortedList.CAS.search_presence_witness

#print axioms Starfish.SkipList.handshake_from_initial
#print axioms Starfish.SkipList.byte_encoding
#print axioms Starfish.SkipList.cleanup_conservation
#print axioms Starfish.SkipList.tower_step_invariant
#print axioms Starfish.SkipList.tower_from_initial
#print axioms Starfish.SkipList.prepare_cannot_erase_mark
#print axioms Starfish.SkipList.tower_unreachable_iff
#print axioms Starfish.SkipList.snip_one_level
#print axioms Starfish.SkipList.final_snip_unreachable
#print axioms Starfish.SkipList.Examples.deletion_during_linking
#print axioms Starfish.SkipList.Examples.paused_notifier_partial_tower
#print axioms Starfish.SkipList.Examples.level_zero_absence_is_insufficient
#print axioms Starfish.SkipList.Examples.frozen_predecessor_history
#print axioms Starfish.SkipList.Examples.frozen_greater_is_not_absence

#print axioms Starfish.SkipList.Routing.move_valid
#print axioms Starfish.SkipList.Routing.move_preserves
#print axioms Starfish.SkipList.Routing.move_no_resurrection
#print axioms Starfish.SkipList.Routing.successful_snip
#print axioms Starfish.SkipList.Routing.absence_probe_sound
#print axioms Starfish.SkipList.Routing.saved_marked_word
#print axioms Starfish.SkipList.Routing.delayed_null_absent
#print axioms Starfish.SkipList.Routing.delayed_greater_absent
#print axioms Starfish.SkipList.cross_level_key_agreement
#print axioms Starfish.SkipList.bypass_absent
#print axioms Starfish.SkipList.cleanup_move_valid
#print axioms Starfish.SkipList.cleanup_bypass_enabled
#print axioms Starfish.SkipList.cleanup_run_projection
#print axioms Starfish.SkipList.completed_cleanup_unreachable
#print axioms Starfish.SkipList.certified_retirement
#print axioms Starfish.SkipList.CleanupExamples.cleanup_with_interference
#print axioms Starfish.SkipList.CleanupExamples.retire_after_checked_cleanup
#print axioms Starfish.SkipList.CleanupExamples.delayed_greater_after_pred_death
#print axioms Starfish.SkipList.CleanupExamples.delayed_null_after_insert
#print axioms Starfish.SkipList.CleanupExamples.absence_without_quiescence_is_unstable
#print axioms Starfish.SkipList.Map.move_valid
#print axioms Starfish.SkipList.Map.move_refines
#print axioms Starfish.SkipList.Map.from_empty
#print axioms Starfish.SkipList.Map.no_revival
#print axioms Starfish.SkipList.Map.publish_cas
#print axioms Starfish.SkipList.Map.pair_update_cas
#print axioms Starfish.SkipList.Map.pair_delete_cas
#print axioms Starfish.SkipList.Map.pair_no_second_winner
#print axioms Starfish.SkipList.Map.entry_write
#print axioms Starfish.SkipList.Map.claim_swap
#print axioms Starfish.SkipList.Map.entry_no_second_winner
#print axioms Starfish.SkipList.Map.move_tracks
#print axioms Starfish.SkipList.Map.miss_witness
#print axioms Starfish.SkipList.Map.pair_value_stable
#print axioms Starfish.SkipList.Map.read_binding
#print axioms Starfish.SkipList.Map.probe_sound
#print axioms Starfish.SkipList.Map.help_front
#print axioms Starfish.SkipList.Map.help_claim
#print axioms Starfish.SkipList.Map.balance
#print axioms Starfish.SkipList.Map.settled_size
#print axioms Starfish.SkipList.Map.Examples.counter_zero_with_live_key
#print axioms Starfish.SkipList.Map.Examples.help_without_counting
#print axioms Starfish.SkipList.Map.Examples.splice_preserves_presence
#print axioms Starfish.SkipList.Map.Examples.delayed_miss_after_reinsert
#print axioms Starfish.SkipList.Routing.retained_path
#print axioms Starfish.SkipList.Routing.observe
#print axioms Starfish.SkipList.Routing.replacement_absent
#print axioms Starfish.SkipList.Routing.bypass_enabled
#print axioms Starfish.SkipList.Routing.recover_below
#print axioms Starfish.SkipList.Routing.unlink_safe
#print axioms Starfish.SkipList.Search.tick_safe
#print axioms Starfish.SkipList.Search.run_lower
#print axioms Starfish.SkipList.Search.search_result
#print axioms Starfish.SkipList.find_candidate
#print axioms Starfish.SkipList.searched_insert
#print axioms Starfish.SkipList.upper_publish
#print axioms Starfish.SkipList.map_routing
#print axioms Starfish.SkipList.Projection.dropped_marked
#print axioms Starfish.SkipList.Projection.lower_move
#print axioms Starfish.SkipList.Projection.project_move
#print axioms Starfish.SkipList.Projection.build_projects
#print axioms Starfish.SkipList.Projection.ready
#print axioms Starfish.SkipList.Projection.owner_quiet
#print axioms Starfish.SkipList.Projection.mark_enabled
#print axioms Starfish.SkipList.Projection.walk_projects
#print axioms Starfish.SkipList.Projection.sweep_projects
#print axioms Starfish.SkipList.Projection.physical_delete
#print axioms Starfish.SkipList.Projection.map_history
#print axioms Starfish.SkipList.Projection.searched_delete
#print axioms Starfish.SkipList.RefinementExamples.search_to_retirement
#print axioms Starfish.SkipList.RefinementExamples.helped_update
#print axioms Starfish.SkipList.RefinementExamples.upper_only_rejected
#print axioms Starfish.SkipList.RefinementExamples.descend_after_reinsert
#print axioms Starfish.SkipList.RefinementExamples.identity_walk
#print axioms Starfish.SkipList.RefinementExamples.arbitrarily_chosen_equal_pred_is_unsafe
#print axioms Starfish.SkipList.RefinementExamples.hint_frozen_after_selection

/-! Check declarations with the Starfish namespace prefix, including helper
theorems outside the inventory above. This is an audit command,
not a tactic or an additional axiom used to establish any theorem. -/
open Lean in
run_cmd do
  let env ← getEnv
  let allowed := #[``propext, ``Classical.choice, ``Quot.sound]
  let mut checked := 0
  for (name, _) in env.constants.toList do
    if (`Starfish).isPrefixOf name then
      for axiomName in ← collectAxioms name do
        unless allowed.contains axiomName do
          throwError "unapproved axiom {axiomName} used by {name}"
      checked := checked + 1
  if checked = 0 then
    throwError "no Starfish declarations were audited"
  logInfo m!"Axiom allowlist passed for {checked} Starfish declarations."
