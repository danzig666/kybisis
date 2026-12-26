# Which test shows what

The [plan](implementation-plan.md#test-programme) lists situations that must be tested before a release. This page names the tests
for each. `node tools/docs.mjs` checks in CI that every test named here exists. What a test does not show is
under *Open*.

Tests in `sim` run against a model of the service, and `model.rs` compares that model with the real database. Tests in
`crates/server/tests` and `js/service` run the real server and real clients.

| Plan | Situation | Tests | Open |
|---|---|---|---|
| M01 | Duplicates, any order, lost answers, restarts | `the_merge_is_associative_commutative_and_idempotent`, `a_patch_arriving_before_its_recreation_converges`, `every_scenario_holds`, `every_short_schedule_holds`, `a lost answer does not lose a new vault` | |
| M02 | Deleting against editing and adding again, clocks far ahead | `deletion_beats_an_offline_edit_even_from_a_fast_clock`, `an_explicit_add_after_reading_the_deletion_brings_it_back_fresh`, `an_unseen_second_deletion_wins_until_someone_adds_after_seeing_both`, `a_future_stamp_is_held_until_its_time` | |
| M03 | A cloned device | `a_cloned_device_deletes_independently`, `clocks_and_clones` | |
| S01 | Devices are ahead of a restored server | `s01_devices_ahead_of_a_restored_service_repair_it`, `s01_cursor_tags_catch_an_unannounced_restore`, `a_restored_server_waits_for_the_administrator` | |
| S02 | Changes during compaction, crashes, positions that are gone, the limit of the log | `s02_a_retry_with_a_newer_cursor_finds_its_receipt`, `s02_the_tail_bound_stops_appends_until_someone_compacts`, `s02_an_append_after_a_compacted_cursor_changes_nothing`, `an_append_during_compaction_survives_it`, `confirmed_edits_survive_the_death_of_the_server` | Loss of power |
| S03 | A first copy that is interrupted, or takes longer than its pin | `s03_a_download_resumes_after_a_restart_and_starts_over_after_its_pin`, `sixteen_mebibytes_arrive_over_a_connection_that_keeps_failing` | |
| R01 | Removing a device in every circumstance | `a_device_that_was_away_follows_and_a_removed_one_does_not`, `a_removal_survives_lost_answers`, `two_administrators_remove_at_the_same_time`, `a_restore_does_not_bring_a_removed_device_back`, `removals_and_restores` | |
| R02 | Forged notes and lists | `r02_a_note_the_administrator_did_not_sign_changes_nothing`, `r02_only_the_administrator_replaces`, `r02_an_unknown_vault_is_never_created_by_a_device` | |
| R03 | A recovery sheet after several replacements, and one that was replaced | `r03_a_sheet_follows_the_vault_and_a_new_one_ends_it`, `a_removal_survives_lost_answers` | |
| P01 | Connecting: strangers, busy and expired exchanges, two televisions | `p01_a_stranger_cannot_use_the_relay_for_someone_elses_exchange`, `p01_only_the_two_sides_can_do_anything`, `the_number_of_exchanges_is_limited`, `an_exchange_ends_by_itself`, `two_new_devices_make_a_vault_while_they_connect`, `two_televisions_connect_with_digits_and_keep_everything` | Letting a phone manage a vault later that a television made |
| P02 | A clock in 1970 or 2099 | `drafts_made_with_a_wrong_clock_are_stamped_once_it_is_corrected`, `clocks_and_clones` | A television whose clock is so wrong that HTTPS fails |
| A01 | Two apps on one device | `an_import_works_without_the_service_and_only_for_the_same_application`, `a_file_carries_everything_to_a_device_that_was_never_connected`, `recovery_leaves_other_files_alone`, `a01_two_apps_of_one_device_do_not_depend_on_each_other` | |
| X01 | Combining two vaults | `two vaults are combined, whatever gets lost`, `what_was_deleted_in_one_vault_stays_in_another`, `a_device_that_comes_back_brings_its_deletions` | |
| X02 | Moving to another server | `x02_a_lost_request_does_not_matter`, `x02_a_lost_answer_does_not_matter`, `x02_a_service_can_end_at_any_moment`, `x02_a_vault_moves_and_every_request_can_be_repeated` | |
| D01 | No space on the disk, killed programs, upgrades, backups while somebody writes | `a_failed_commit_acknowledges_nothing`, `confirmed_edits_survive_the_death_of_the_server`, `a_database_from_before_gets_what_moving_needs`, `a_newer_database_is_left_alone`, `an_upgrade_that_fails_changes_nothing` | A disk that is really full |
| C01 | All implementations agree | `the shared fixtures agree with the Rust implementation`, `both implementations read, write and compact one vault`, `a_program_in_c_connects_two_devices` | Android runs the Rust code, not the fixtures |
| L01 | A million vaults, 30,000 waiting devices | [Measured](load.md) | A server on a machine of its own |
| Q01 | The last byte | `q01_the_last_byte_fits_and_the_next_does_not` | |
| Q02, Q03 | Allowances change while devices are connected | `q02_q03_allowances_follow_the_default_or_the_override`, `a_vault_grows_past_its_allowance_while_devices_are_connected` | |
| Q04 | A vault above its allowance | `q04_a_vault_over_its_allowance_can_shrink_and_be_read`, `an_administrator_makes_room_where_not_even_a_deletion_fits` | |
| Q05 | Large vaults | `sixteen_mebibytes_arrive_over_a_connection_that_keeps_failing`, `a_large_vault_arrives_whole` | 1 GiB. 256 MiB was tried once: 170 s to write, 18 s to read |
| Q06 | Two writers and the last bytes, and repeating | `a_race_for_the_last_bytes_cannot_overcommit`, `q06_an_accepted_operation_is_charged_once` | |
| Q07 | Compacting in a full vault, with and without space on the disk | `a_full_disk_stops_growth_before_it_stops_compaction`, `unfinished_uploads_share_a_bounded_pool` | A disk that is really full |
| Q08 | Allowances after a removal or a move | `q08_the_successor_keeps_the_allowance_and_what_was_over_it`, `q08_a_removal_and_a_move_do_not_meet_halfway` | |
| Q09 | A configuration that makes no sense | `the_example_is_valid_and_mistakes_are_not`, `a_reload_reports_what_it_cannot_change` | |
| Q10 | A device without enough space for a copy | `q10_a_device_without_space_for_a_new_copy_keeps_what_it_has` | It says that its storage fails, but not before it began |
