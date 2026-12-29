// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The literal Rails routing DSL of `config/routes.rb` and the files it
//! draws (`config/routes/*.rb`), read statically: verb declarations
//! (`get`, `post`, `put`, `patch`, `delete`, `match ... via:`), `root`,
//! `resources`/`resource` with `only:`/`except:`/`controller:`/`path:`/
//! `param:`, `member`/`collection`, `namespace`, `scope` (path and
//! `module:`), `controller` blocks, and `mount`.
//!
//! Each route keeps its verb, its path as Rails composes it and, when the
//! declaration names it literally, the `controller#action` it dispatches to.
//! A path or target that is not a literal (a variable, an interpolated
//! string, a lambda `to:`) yields no route, never a guessed one; a `mount`
//! keeps the mounted constant with no action; `concern`/`concerns`,
//! `direct`, `resolve` and `draw` (the drawn file is read on its own, with
//! no prefix) are not modelled.
//! <https://guides.rubyonrails.org/routing.html>

pub use crate::mvp_index::ruby::routes::{
    MAX_ROUTES, Route, camelize_path, is_routes_file, pluralize, singularize,
};

/// The routes a routes file declares, in source order.
pub fn routes(content: &[u8]) -> Vec<Route> {
    let Some(tree) = super::parse_file("config/routes.rb", content) else {
        return Vec::new();
    };
    crate::mvp_index::ruby::routes::standalone(tree.root_node(), content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(source: &str) -> Vec<String> {
        routes(source.as_bytes())
            .iter()
            .map(|r| format!("{} {} {}", r.verb, r.path, r.handler()))
            .collect()
    }

    #[test]
    fn routes_should_compose_namespaces_resources_and_verbs() {
        let source = r#"Rails.application.routes.draw do
  root "home#index"
  namespace :admin do
    root to: "dashboard#show"
    resources :orders, only: [:index, :create] do
      member do
        post :refund
      end
      get :export, on: :collection
      get "preview", action: :show_preview, on: :member
      resources :line_items, only: :destroy
    end
    resource :profile, except: [:new, :create, :destroy]
  end
  resources :orders, only: [:show]
  resources :posts, only: [], module: :blog do
    resources :comments, only: :index
    get "feed", to: "feeds#show"
  end
  scope "/shop", module: "store" do
    get "cart" => "carts#show"
    get "checkout", to: "checkouts#new"
  end
  scope module: :api do
    patch "items/:id", controller: "items", action: :update
  end
  controller :pages do
    get "about" => :about
  end
  get "help/faq"
  match "search", to: "search#query", via: [:get, :post]
  mount Sidekiq::Web => "/sidekiq"
  mount Blog::Engine, at: "/blog"
end
"#;
        assert_eq!(
            table(source),
            [
                "GET / home#index (HomeController#index)",
                "GET /admin admin/dashboard#show (Admin::DashboardController#show)",
                "GET /admin/orders admin/orders#index (Admin::OrdersController#index)",
                "POST /admin/orders admin/orders#create (Admin::OrdersController#create)",
                "POST /admin/orders/:id/refund admin/orders#refund (Admin::OrdersController#refund)",
                "GET /admin/orders/export admin/orders#export (Admin::OrdersController#export)",
                "GET /admin/orders/:id/preview admin/orders#show_preview (Admin::OrdersController#show_preview)",
                "DELETE /admin/orders/:order_id/line_items/:id admin/line_items#destroy (Admin::LineItemsController#destroy)",
                "GET /admin/profile/edit admin/profiles#edit (Admin::ProfilesController#edit)",
                "GET /admin/profile admin/profiles#show (Admin::ProfilesController#show)",
                "PATCH /admin/profile admin/profiles#update (Admin::ProfilesController#update)",
                "PUT /admin/profile admin/profiles#update (Admin::ProfilesController#update)",
                "GET /orders/:id orders#show (OrdersController#show)",
                "GET /posts/:post_id/comments blog/comments#index (Blog::CommentsController#index)",
                "GET /posts/:post_id/feed blog/feeds#show (Blog::FeedsController#show)",
                "GET /shop/cart store/carts#show (Store::CartsController#show)",
                "GET /shop/checkout store/checkouts#new (Store::CheckoutsController#new)",
                "PATCH /items/:id api/items#update (Api::ItemsController#update)",
                "GET /about pages#about (PagesController#about)",
                "GET /help/faq help#faq (HelpController#faq)",
                "GET /search search#query (SearchController#query)",
                "POST /search search#query (SearchController#query)",
                "MOUNT /sidekiq mount Sidekiq::Web",
                "MOUNT /blog mount Blog::Engine",
            ]
        );
    }

    #[test]
    fn quoted_symbols_should_read_like_plain_ones() {
        let source = "Rails.application.routes.draw do\n  resources :\"orders\", only: [:\"show\"]\n  get :\"ping\", to: \"health#ping\"\n  get :\"x#{y}\", to: \"a#b\"\nend\n";
        assert_eq!(
            table(source),
            [
                "GET /orders/:id orders#show (OrdersController#show)",
                "GET /ping health#ping (HealthController#ping)",
            ]
        );
    }

    #[test]
    fn nested_multi_name_resources_should_stop_at_the_route_cap() {
        // Each level names two resources, so the innermost block is reached
        // 2^20 times without a bound.
        let mut source = String::from("Rails.application.routes.draw do\n");
        for depth in 0..20 {
            source.push_str(&format!("resources :a{depth}, :b{depth} do\n"));
        }
        source.push_str(&"end\n".repeat(21));
        let started = std::time::Instant::now();
        let found = routes(source.as_bytes());
        assert_eq!(found.len(), MAX_ROUTES);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn dynamic_routes_should_yield_nothing_rather_than_a_guess() {
        let source = r#"Rails.application.routes.draw do
  get path_var, to: "a#b"
  get "x/#{y}", to: "a#b"
  get "lambda", to: ->(env) { [200, {}, []] }
  get "rack", to: RackApp
  resources resource_name
  resources :orders, only: allowed
  namespace ns do
    get "inside", to: "a#b"
  end
  match "any", to: "a#b"
  concern :commentable do
    resources :comments
  end
  draw :admin
  mount engine, at: "/x"
  get "orders/:id"
  get "files/*path"
  get "feed(.:format)"
  get "old/path", to: redirect("/new")
  match "a/b", to: redirect("/c"), via: :get
  get "c/d", action: some_action
  get "e/f", controller: some_controller
  controller :pages do
    get "orders/:id"
    get "a/b"
    get "health", to: HealthApp
  end
  resources :photos, only: [] do
    get "nested/path"
    get "legacy", to: redirect("/x")
  end
end
"#;
        assert_eq!(table(source), Vec::<String>::new());
    }

    #[test]
    fn routes_files_should_be_the_main_one_and_drawn_ones() {
        for path in [
            "config/routes.rb",
            "engines/billing/config/routes.rb",
            "config/routes/admin.rb",
            "config/routes/api/v1.rb",
        ] {
            assert!(is_routes_file(path), "{path}");
        }
        for path in [
            "app/config/routes.rbx",
            "config/router.rb",
            "myconfig/routes.rb",
            "config/routes/readme.md",
            "lib/routes.rb",
        ] {
            assert!(!is_routes_file(path), "{path}");
        }
    }

    #[test]
    fn inflections_should_follow_the_regular_english_rules() {
        for (plural, singular) in [
            ("orders", "order"),
            ("categories", "category"),
            ("boxes", "box"),
            ("addresses", "address"),
            ("glass", "glass"),
            ("sizes", "size"),
            ("statuses", "status"),
            ("order_statuses", "order_status"),
            ("aliases", "alias"),
            ("buses", "bus"),
            ("status", "status"),
            ("alias", "alias"),
            ("bus", "bus"),
        ] {
            assert_eq!(singularize(plural), singular, "{plural}");
        }
        for (singular, plural) in [
            ("profile", "profiles"),
            ("category", "categories"),
            ("key", "keys"),
            ("box", "boxes"),
            ("address", "addresses"),
            ("settings", "settings"),
            ("status", "statuses"),
            ("order_status", "order_statuses"),
            ("alias", "aliases"),
            ("bus", "buses"),
        ] {
            assert_eq!(pluralize(singular), plural, "{singular}");
        }
        assert_eq!(camelize_path("admin/order_items"), "Admin::OrderItems");
    }
}

#[cfg(test)]
mod audited_contract_tests {
    use super::*;

    #[test]
    fn constraints_and_defaults_blocks_should_preserve_each_route_and_its_target() {
        let source=b"constraints host: 'example.com' do\n defaults format: :json do\n get '/one', to: 'items#show'\n get '/bad', to: '#show'\n get '/bad2', to: 'items#'\n get '/two', to: 'items#index'\n end\nend";
        let found = routes(source);
        assert_eq!(
            found
                .iter()
                .map(|r| (
                    r.path.as_str(),
                    r.controller.as_deref(),
                    r.action.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                ("/one", Some("items"), Some("show")),
                ("/two", Some("items"), Some("index"))
            ]
        );
    }

    #[test]
    fn wrapper_arguments_should_not_be_walked_as_executed_route_declarations() {
        let source=b"constraints(-> { get '/decoy', to: 'items#bad' }) do\n get '/real', to: 'items#show'\nend";
        assert_eq!(
            routes(source)
                .iter()
                .map(|r| r.path.as_str())
                .collect::<Vec<_>>(),
            ["/real"]
        );
    }
}
