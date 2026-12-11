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
//! - **A constant** (`Report`, `Report.new`): the constant's owner and the
//!   method's must share a chain; a constant the repository does not define
//!   (`Stripe::Customer`) cannot reach its methods, and one it defines but
//!   the site's line cannot place counts.
//! - **Any other value** (`manager.owners_for`, `job.perform`): its type is
//!   unknown, so it counts, except for methods nothing calls on a value:
//!   `initialize` (private, run by `new`), a migration's `change`, `up` and
//!   `down` (run by the migrator) and a controller's resource actions (run
//!   by the router).
//! - **A reference** (`before_action :name`, `send(:name)`, a delegator's
//!   target, a bare name passed as an argument) is sent to `self`, as a call
//!   without receiver; a route's, to the controller it names.
//!
//! An ancestor the graph cannot name (a gem's class, a dynamic `include`)
//! relates nothing, as in the resolver; a block run by `instance_eval` is
//! read with the `self` around it. Every other symbol keeps the name-wide
//! count (`GraphStore::envelope_for_name`).

use super::ruby::{self, constant_path};
use crate::extract::ruby_callbacks::ROUTE_REFERENCE;
use crate::store::{GraphStore, StoreError, SymbolKind, SymbolRow};

/// The resource actions Rails routes dispatch to a controller by name.
/// <https://guides.rubyonrails.org/routing.html#crud-verbs-and-actions>
const RESOURCE_ACTIONS: &[&str] = &[
    "index", "show", "new", "create", "edit", "update", "destroy",
];

/// The methods of a migration the migrator runs.
/// <https://guides.rubyonrails.org/active_record_migrations.html#writing-a-migration>
const MIGRATION_METHODS: &[&str] = &["change", "up", "down"];

/// Decides, for changed symbols, whether an unresolved site may reach them.
/// The Ruby index is built on the first Ruby method asked about, once.
#[derive(Default)]
pub struct UnresolvedReach {
    ruby: Option<ruby::Index>,
}

/// A Ruby method: its owner, the side it is defined on (`#` instance, `.`
/// singleton), its name and the file that defines it.
struct RubyMethod<'a> {
    owner: &'a str,
    separator: char,
    name: &'a str,
    path: String,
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
    pub fn may_reach(&mut self, store: &GraphStore, sym: &SymbolRow) -> Result<bool, StoreError> {
        if !store.envelope_for_name(&sym.name)?.lower_bound {
            return Ok(false);
        }
        let Some(method) = ruby_method(store, sym)? else {
            return Ok(true);
        };
        let index = match &mut self.ruby {
            Some(index) => index,
            slot => slot.insert(ruby::Index::build(store)?),
        };
        if !index.names_a_constant(method.owner) {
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
            if may_call(index, &method, &site?) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// `sym` as a Ruby method, or `None` for any other symbol.
fn ruby_method<'a>(
    store: &GraphStore,
    sym: &'a SymbolRow,
) -> Result<Option<RubyMethod<'a>>, StoreError> {
    if sym.kind != SymbolKind::Method {
        return Ok(None);
    }
    let Some(file) = store.file_by_id(sym.file_id)? else {
        return Ok(None);
    };
    if file.lang != "ruby" {
        return Ok(None);
    }
    Ok(
        split_owner(&sym.qualified, &sym.name).map(|(owner, separator)| RubyMethod {
            owner,
            separator,
            name: &sym.name,
            path: file.path,
        }),
    )
}

/// `Admin::Report#run` with name `run` → (`Admin::Report`, `#`).
fn split_owner<'a>(qualified: &'a str, name: &str) -> Option<(&'a str, char)> {
    let head = qualified.strip_suffix(name)?;
    let separator = head.chars().last().filter(|c| matches!(c, '#' | '.'))?;
    let owner = &head[..head.len() - 1];
    (!owner.is_empty()).then_some((owner, separator))
}

/// The class or module whose `self` a site runs with: the owner of its
/// enclosing method, or the class or module whose body holds it.
fn site_owner(qualified: Option<String>, kind: Option<&str>, name: Option<&str>) -> Option<String> {
    let qualified = qualified?;
    match kind? {
        "method" => split_owner(&qualified, name?).map(|(owner, _)| owner.to_string()),
        "class" | "module" => Some(qualified),
        _ => None,
    }
}

fn may_call(index: &ruby::Index, method: &RubyMethod<'_>, site: &Site) -> bool {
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
            Some(controller) => related(index, controller, method.owner),
            None => self_call(index, method, site),
        };
    }
    match receiver {
        None | Some("self") => self_call(index, method, site),
        Some(receiver) => match constant_receiver(receiver) {
            Some(path) => match index.constant(site.file_id, path, Some(site.line)) {
                Some(owner) => related(index, &owner, method.owner),
                None => index.names_a_constant(path),
            },
            None => !called_by_the_framework_only(method),
        },
    }
}

fn self_call(index: &ruby::Index, method: &RubyMethod<'_>, site: &Site) -> bool {
    match &site.owner {
        Some(owner) => related(index, owner, method.owner),
        None => index.is_module(method.owner),
    }
}

/// The constant a receiver names: `Report`, or `Report` in `Report.new` and
/// `Job.set`, whose value is an instance, or a configured job, of it.
fn constant_receiver(receiver: &str) -> Option<&str> {
    let path = match receiver.rsplit_once('.') {
        Some((path, "new" | "set")) => path,
        _ => receiver,
    };
    constant_path(path).then_some(path)
}

/// True when one of `a` and `b` is on a lookup chain of the other.
fn related(index: &ruby::Index, a: &str, b: &str) -> bool {
    index.reaches(a, b) || index.reaches(b, a)
}

/// Methods Ruby or Rails call by name, never application code on a value.
/// <https://docs.ruby-lang.org/en/master/syntax/methods_rdoc.html#label-Visibility>
fn called_by_the_framework_only(method: &RubyMethod<'_>) -> bool {
    method.name == "initialize"
        || (MIGRATION_METHODS.contains(&method.name) && is_migration(&method.path))
        || (method.separator == '#'
            && RESOURCE_ACTIONS.contains(&method.name)
            && method.owner.ends_with("Controller"))
}

/// A file under `db/migrate/`, or a database's own `db/<name>_migrate/`.
fn is_migration(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    segments
        .windows(2)
        .any(|pair| pair[0] == "db" && (pair[1] == "migrate" || pair[1].ends_with("_migrate")))
}
