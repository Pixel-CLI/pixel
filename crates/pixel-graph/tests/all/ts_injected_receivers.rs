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
use pixel_graph::{EdgeKind, GraphStore};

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

/// `(caller, callee file, callee)` of every calls edge of the store.
fn call_edges(store: &GraphStore) -> Vec<(String, String, String)> {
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
                edges.push((symbol.qualified.clone(), callee.0, callee.1));
            }
        }
    }
    edges.sort();
    edges
}

fn expected() -> Vec<(String, String, String)> {
    let edge = |file: &str, callee: &str| {
        (
            "CheckoutService.pay".to_string(),
            format!("src/{file}"),
            callee.to_string(),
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
