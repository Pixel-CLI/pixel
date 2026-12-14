// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Whether an unresolved call site of a symbol's name may be a caller the
//! graph missed: the question `what-changed` and `impact` ask before they
//! raise a risk one step for unresolved sites.
//!
//! A name alone says little in a large Ruby repository: thousands of sites
//! write `create`, `change` or `call`, and almost none of them can run a
//! given migration's `change` or a controller's `create`. For a Ruby method,
//! a site counts only when Ruby could dispatch it to that method:
//!
//! - **Another language** never: a Ruby method runs when Ruby code calls it.
//! - **No receiver, or `self`**: Ruby looks the name up from the class or
//!   module around the site, so the site's owner and the method's owner
//!   must share a lookup chain (`ruby_mixins`), one inheriting, including,
//!   prepending or extending the other. A site outside any class (a script,
//!   an RSpec block) can reach a module's method, which may be mixed into
//!   anything (`config.include`), never a class's.
//! - **A constant** (`Report`, `Report.new` without a known override): the constant's owner and the
//!   method's must share a chain; a constant the repository does not define
//!   (`Stripe::Customer`) cannot reach its methods, and one it defines but
//!   the site's line cannot place counts.
//! - **Any other value** (`manager.owners_for`, `job.perform`): its type is
//!   unknown. Keep it as a possible caller, including for Rails lifecycle
//!   methods and an `initialize` whose visibility has been changed.
//! - **A reference** (`before_action :name`, `send(:name)`, a delegator's
//!   target, a bare name passed as an argument) is sent to `self`, as a call
//!   without receiver; a route's, to the controller it names.
//!
//! An ancestor the graph cannot name (a gem's class, a dynamic `include`)
//! relates nothing, as in the resolver; a block run by `instance_eval` is
//! read with the `self` around it. TS/JS functions and methods use lexical
//! bindings and receiver evidence in `script`. Other symbols keep the name-wide
//! count (`GraphStore::envelope_for_name`).

mod script;

use super::ruby::{self, constant_path};
use crate::extract::ruby_callbacks::ROUTE_REFERENCE;
use crate::store::{GraphStore, StoreError, SymbolKind, SymbolRow};

/// Decides, for changed symbols, whether an unresolved site may reach them.
/// The Ruby index is built on the first Ruby method asked about, once.
#[derive(Debug, Default)]
pub struct UnresolvedReach {
    ruby: Option<ruby::Index>,
}

/// One unresolved row of the method's name, as stored.
struct Site {
    file_id: i64,
    line: u32,
    receiver: Option<String>,
    kind: String,
    lang: String,
    /// The class or module around the site, when there is one.
    owner: Option<String>,
}

impl UnresolvedReach {
    /// True when some unresolved site of `sym`'s name may be a caller of
    /// `sym` the graph missed (see the module documentation).
    pub fn may_reach(
        &mut self,
        store: &GraphStore,
        sym: &SymbolRow,
        has_same_name_sites: bool,
    ) -> Result<bool, StoreError> {
        if !has_same_name_sites {
            return Ok(false);
        }
        if !matches!(sym.kind, SymbolKind::Function | SymbolKind::Method) {
            return Ok(true);
        }
        let Some(file) = store.file_by_id(sym.file_id)? else {
            return Ok(true);
        };
        if crate::extract::is_script(&file.lang) {
            return script::may_reach(store, sym);
        }
        if file.lang != "ruby" || sym.kind != SymbolKind::Method {
            return Ok(true);
        }
        let Some(owner) = split_owner(&sym.qualified, &sym.name) else {
            return Ok(true);
        };
        let index = match &mut self.ruby {
            Some(index) => index,
            slot => slot.insert(ruby::Index::build(store)?),
        };
        if !index.names_a_constant(owner) {
            // An owner the index does not know: no chain to judge by.
            return Ok(true);
        }
        let mut stmt = store.conn().prepare_cached(
            "SELECT u.file_id, u.site_line, u.receiver, u.kind, f.lang, e.qualified, e.kind, e.name
               FROM unresolved_calls u JOIN files f ON f.id = u.file_id
               LEFT JOIN symbols e ON e.id = u.enclosing_symbol_id
              WHERE u.name = ?1",
        )?;
        let rows = stmt.query_map([&sym.name], |r| {
            let qualified: Option<String> = r.get(5)?;
            let kind: Option<String> = r.get(6)?;
            let name: Option<String> = r.get(7)?;
            Ok(Site {
                file_id: r.get(0)?,
                line: r.get(1)?,
                receiver: r.get(2)?,
                kind: r.get(3)?,
                lang: r.get(4)?,
                owner: site_owner(qualified, kind.as_deref(), name.as_deref()),
            })
        })?;
        for site in rows {
            if may_call(index, owner, &site?) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// `Admin::Report#run` with name `run` → `Admin::Report`.
fn split_owner<'a>(qualified: &'a str, name: &str) -> Option<&'a str> {
    let head = qualified.strip_suffix(name)?;
    let owner = head.strip_suffix(['#', '.'])?;
    (!owner.is_empty()).then_some(owner)
}

/// The class or module whose `self` a site runs with: the owner of its
/// enclosing method, or the class or module whose body holds it.
fn site_owner(qualified: Option<String>, kind: Option<&str>, name: Option<&str>) -> Option<String> {
    let qualified = qualified?;
    match kind? {
        "method" => split_owner(&qualified, name?).map(str::to_string),
        "class" | "module" => Some(qualified),
        _ => None,
    }
}

fn may_call(index: &ruby::Index, target_owner: &str, site: &Site) -> bool {
    if site.lang != "ruby" {
        return false;
    }
    let receiver = site.receiver.as_deref().map(str::trim);
    if site.kind == "references" {
        // A reference's `receiver` is the call that received the name. A
        // route names its controller; every other Ruby reference is sent to
        // `self`: a callback, `send(:name)`, an alias or delegator's target,
        // or a bare name passed as an argument.
        return match receiver.and_then(|arg_of| arg_of.strip_prefix(ROUTE_REFERENCE)) {
            Some(controller) => related(index, controller, target_owner),
            None => self_call(index, target_owner, site),
        };
    }
    match receiver {
        None | Some("self") => self_call(index, target_owner, site),
        Some(receiver) => match constant_receiver(receiver) {
            Some(path) => match index.constant(site.file_id, path, Some(site.line)) {
                Some(owner) => {
                    let factory = receiver.ends_with(".new") && index.overrides_new(&owner);
                    factory || related(index, &owner, target_owner)
                }
                None => index.names_a_constant(path),
            },
            None => true,
        },
    }
}

fn self_call(index: &ruby::Index, target_owner: &str, site: &Site) -> bool {
    match &site.owner {
        Some(owner) => {
            related(index, owner, target_owner)
                || (crate::extract::ruby_instance_blocks::is_group(owner)
                    && index.is_module(target_owner))
        }
        None => index.is_module(target_owner),
    }
}

/// The constant a receiver names directly or calls `new` on.
fn constant_receiver(receiver: &str) -> Option<&str> {
    let path = match receiver.rsplit_once('.') {
        Some((path, "new")) => path,
        _ => receiver,
    };
    constant_path(path).then_some(path)
}

/// True when one of `a` and `b` is on a lookup chain of the other.
fn related(index: &ruby::Index, a: &str, b: &str) -> bool {
    index.reaches(a, b) || index.reaches(b, a)
}
