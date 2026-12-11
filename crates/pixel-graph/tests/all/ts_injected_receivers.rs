// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! A TS method called on a field whose class the code states — a
//! constructor parameter property, the way dependency injection hands a
//! service over, or a typed field — links to that class's method, not to
//! whichever same-name method another class defines: on a full build and
//! after an incremental update of the caller, the target, the competing
//! class, or a new file defining a class of the same name.

use std::fs;

use pixel_graph::build::{build_graph, update_file};
use pixel_graph::{EdgeKind, GraphStore, Tier};

const USERS: &str = "\
export class UserService {
  markYearly(id: string): string {
    return id;
  }
  findById(id: string): string {
    return id;
  }
}
";
const ORDERS: &str = "\
export class OrderService {
  findById(id: string): string {
    return id;
  }
}
";
const CHECKOUT: &str = "\
import { UserService } from '../user/user.service';
import { OrderService } from '../order/order.service';

export class CheckoutService {
  private readonly orderService: OrderService;

  constructor(private readonly userService: UserService, orders: OrderService) {
    this.orderService = orders;
  }

  pay(id: string): void {
    this.userService.markYearly(id);
    this.userService.findById(id);
    this.orderService.findById(id);
  }

  handlers() {
    // `this` is the object literal here, which has no `userService`.
    return { run(id: string) { this.userService.findById(id); } };
  }
}
";
/// A class of the same name the checkout does not import.
const LEGACY_USERS: &str = "\
export class UserService {
  findById(id: string): string {
    return id;
  }
}
";

/// `(caller, callee file, callee, tier)` of every calls edge of the store.
fn call_edges(store: &GraphStore) -> Vec<(String, String, String, Tier)> {
    let mut edges = Vec::new();
    for file in store.files().unwrap() {
        for symbol in store.symbols_in_file(file.id).unwrap() {
            for edge in store.edges_from(symbol.id, Some(EdgeKind::Calls)).unwrap() {
                let callee = store
                    .conn()
                    .query_row(
                        "SELECT f.path, s.qualified FROM symbols s JOIN files f ON f.id = s.file_id
                          WHERE s.id = ?1",
                        [edge.dst_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .unwrap();
                edges.push((symbol.qualified.clone(), callee.0, callee.1, edge.tier));
            }
        }
    }
    edges.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    edges
}

/// A typed receiver asserts the field's class, not the callee: `probable`.
fn expected() -> Vec<(String, String, String, Tier)> {
    let edge = |file: &str, callee: &str| {
        (
            "CheckoutService.pay".to_string(),
            format!("src/{file}"),
            callee.to_string(),
            Tier::Probable,
        )
    };
    vec![
        edge("order/order.service.ts", "OrderService.findById"),
        edge("user/user.service.ts", "UserService.findById"),
        edge("user/user.service.ts", "UserService.markYearly"),
    ]
}

#[test]
fn a_call_on_an_injected_field_links_to_the_method_of_its_stated_class() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    for dir in ["user", "order", "payment", "legacy"] {
        fs::create_dir_all(src.join(dir)).unwrap();
    }
    fs::write(src.join("user/user.service.ts"), USERS).unwrap();
    fs::write(src.join("order/order.service.ts"), ORDERS).unwrap();
    fs::write(src.join("payment/checkout.service.ts"), CHECKOUT).unwrap();
    let db = root.path().join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root.path(), &db).unwrap();
    let edges = |when: &str| {
        assert_eq!(
            call_edges(&GraphStore::open(&db).unwrap()),
            expected(),
            "{when}"
        );
    };
    edges("full build");

    for (path, source) in [
        ("src/payment/checkout.service.ts", CHECKOUT),
        ("src/user/user.service.ts", USERS),
        ("src/order/order.service.ts", ORDERS),
    ] {
        fs::write(root.path().join(path), format!("{source}// touched\n")).unwrap();
        update_file(root.path(), &db, path).unwrap();
        edges(&format!("after an update of {path}"));
    }
    fs::write(src.join("legacy/user.service.ts"), LEGACY_USERS).unwrap();
    update_file(root.path(), &db, "src/legacy/user.service.ts").unwrap();
    edges("after a second UserService appeared");
}

const CONFIG: &str = "\
export class ConfigService {
  get(key: string): string {
    return key;
  }
}
";
/// Another `get`, so the name alone stays ambiguous.
const CACHE: &str = "\
export class Cache {
  get(key: string): string {
    return key;
  }
}
";
const APP: &str = "\
import { ConfigService } from '@nestjs/config';
import { UserService as Users } from './user/user.service';

export class AppService {
  constructor(
    private readonly config: ConfigService,
    private readonly users: Users,
  ) {}

  boot(): void {
    this.config.get('PORT');
    this.users.findById('me');
  }
}
";

#[test]
fn a_package_type_should_not_take_a_same_named_class_and_an_alias_should_reach_its_own() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    for dir in ["user", "order", "config", "cache"] {
        fs::create_dir_all(src.join(dir)).unwrap();
    }
    fs::write(src.join("user/user.service.ts"), USERS).unwrap();
    fs::write(src.join("order/order.service.ts"), ORDERS).unwrap();
    fs::write(src.join("config/config.service.ts"), CONFIG).unwrap();
    fs::write(src.join("cache/cache.ts"), CACHE).unwrap();
    fs::write(src.join("app.service.ts"), APP).unwrap();
    let db = root.path().join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root.path(), &db).unwrap();
    // `ConfigService` is `@nestjs/config`'s: the repository's class of that
    // name is not it, and `get` alone names two methods. `Users` is the
    // imported `UserService` under another name.
    let want = vec![(
        "AppService.boot".to_string(),
        "src/user/user.service.ts".to_string(),
        "UserService.findById".to_string(),
        Tier::Probable,
    )];
    let boot = |when: &str| {
        let edges: Vec<_> = call_edges(&GraphStore::open(&db).unwrap())
            .into_iter()
            .filter(|e| e.0 == "AppService.boot")
            .collect();
        assert_eq!(edges, want, "{when}");
    };
    boot("full build");
    for (path, source) in [
        ("src/app.service.ts", APP),
        ("src/config/config.service.ts", CONFIG),
        ("src/user/user.service.ts", USERS),
    ] {
        fs::write(root.path().join(path), format!("{source}// touched\n")).unwrap();
        update_file(root.path(), &db, path).unwrap();
        boot(&format!("after an update of {path}"));
    }
}

const BARREL: &str = "export { UserService } from './user.service';\n";
const BILLING: &str = "\
import { UserService } from './user';

export class Billing {
  constructor(private readonly users: UserService) {}

  charge(): void {
    this.users.findById('me');
  }
}
";

#[test]
fn a_type_imported_through_a_barrel_should_still_reach_its_class() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    fs::create_dir_all(src.join("user")).unwrap();
    fs::write(src.join("user/user.service.ts"), USERS).unwrap();
    fs::write(src.join("user/index.ts"), BARREL).unwrap();
    // A second `findById` keeps the method name alone ambiguous.
    fs::write(src.join("orders.ts"), ORDERS).unwrap();
    fs::write(src.join("billing.ts"), BILLING).unwrap();
    let db = root.path().join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root.path(), &db).unwrap();
    let edges: Vec<_> = call_edges(&GraphStore::open(&db).unwrap())
        .into_iter()
        .filter(|e| e.0 == "Billing.charge")
        .collect();
    assert_eq!(
        edges,
        vec![(
            "Billing.charge".to_string(),
            "src/user/user.service.ts".to_string(),
            "UserService.findById".to_string(),
            Tier::Probable,
        )]
    );
}
