// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

#![cfg_attr(
    test,
    expect(clippy::disallowed_methods, reason = "fixtures run real subprocesses")
)]

//! Single integration-test binary for `pixel-graph`: each former `tests/<name>.rs`
//! is a module here, so cargo links one executable instead of one per file.

mod changes_consumers;
mod changes_suggested_tests;
mod changes_uncovered;
mod class_arrow_methods;
mod concept_engine1_audit;
mod concept_tests;
mod crux_lines;
mod env_read_concepts;
mod go_package_calls;
mod graph_shadow;
mod graph_source_switch;
mod import_resolution;
mod js_assignment_facts;
mod mvp_adapter;
mod mvp_adapter_ruby;
mod mvp_integrity;
mod qualified_symbol_lookup;
mod rails_routes;
mod resolve_receiver_shadowing;
mod ruby_ancestors;
mod ruby_bare_calls;
mod ruby_callbacks;
mod ruby_constant_receivers;
mod ruby_generated_methods;
mod ruby_instance_blocks;
mod ruby_projects;
mod ruby_rspec_described_class;
mod ruby_source_switch;
mod same_named_definitions;
mod scoped_symbol_lookup;
mod ts_bare_calls;
mod ts_import_specifiers;
mod ts_injected_receivers;
mod unresolved_diagnostic;
mod unresolved_reach;
