use tree_sitter::Node;

use super::{
    Link, Reader, Scope, is_a_call, is_a_method, is_a_name, is_nameless, joined, last_part,
    named_children,
};

pub(super) fn read(reader: &mut Reader, root: Node) {
    let text = String::from_utf8_lossy(reader.contents);
    let says = |what: &str| text.contains(what);
    let reading = Reading {
        // `Get` is what a client is asked for as well, so the file has to use such a router.
        has_a_router_with_names_in_title_case: ["/chi", "/fiber", "/router", "/mux"]
            .into_iter()
            .any(says),
        names_the_handler_first: says("labstack/echo"),
    };
    reading.node(reader, root, &mut Scope::default());
}

struct Reading {
    has_a_router_with_names_in_title_case: bool,
    /// Whatever stands behind it wraps it. With the other routers it is the last.
    names_the_handler_first: bool,
}

impl Reading {
    fn node(&self, reader: &mut Reader, node: Node, scope: &mut Scope) {
        match node.kind() {
            "function_declaration" | "method_declaration" => {
                let name = node.child_by_field_name("name");
                let name = name.map(|name| reader.text(name)).unwrap_or_default();
                self.children(reader, node, &mut Scope::around(reader.before(name)));
            }
            "func_literal" => self.children(reader, node, &mut scope.clone()),
            "short_var_declaration" | "assignment_statement" | "var_spec" => {
                self.children(reader, node, scope);
                self.name_a_router(reader, node, scope);
            }
            "call_expression" => self.chain(reader, node, scope),
            _ => self.children(reader, node, scope),
        }
    }

    fn children(&self, reader: &mut Reader, node: Node, scope: &mut Scope) {
        for child in named_children(node) {
            self.node(reader, child, scope);
        }
    }

    /// `api := router.Group("/api")`
    fn name_a_router(&self, reader: &Reader, node: Node, scope: &mut Scope) {
        let (names, values) = match node.kind() {
            "var_spec" => ("name", "value"),
            _ => ("left", "right"),
        };
        let listed = |field: &str| match node.child_by_field_name(field) {
            Some(list) if list.kind() == "expression_list" => named_children(list),
            Some(one) => vec![one],
            None => Vec::new(),
        };
        for (name, value) in listed(names).into_iter().zip(listed(values)) {
            let name = reader.text(name).to_string();
            let prefix = match is_a_call(value) {
                true => self.prefix_of(reader, value, scope),
                false if is_a_name(value) => scope.by_name.get(reader.text(value)).cloned(),
                false => None,
            };
            match prefix {
                Some(prefix) => scope.by_name.insert(name, prefix),
                None => scope.by_name.remove(&name),
            };
        }
    }

    /// What stands before the addresses of the router that a chain of calls gives, if it is
    /// one that is behind another.
    fn prefix_of(&self, reader: &Reader, call: Node, scope: &Scope) -> Option<String> {
        let chain = reader.chain(call);
        let base = chain.base.map(|base| reader.text(base)).unwrap_or_default();
        let mut prefix = scope.by_name.get(base).cloned();
        for link in &chain.links {
            if is_a_group(link.name)
                && let Some(path) = link.arguments.first().and_then(|path| reader.path(*path))
            {
                let before = prefix.as_deref().unwrap_or(&scope.around);
                prefix = Some(joined(before, &path));
            }
        }
        prefix
    }

    fn chain(&self, reader: &mut Reader, call: Node, scope: &mut Scope) {
        let chain = reader.chain(call);
        let base = chain.base.map(|base| reader.text(base)).unwrap_or_default();
        let mut prefix = scope.before(base).to_string();
        let methods: Vec<String> = chain
            .links
            .iter()
            .filter(|link| link.name == "Methods")
            .flat_map(|link| &link.arguments)
            .flat_map(|argument| methods_in(reader, *argument))
            .collect();
        // `router.Path("/users").HandlerFunc(users.List)`
        let mut path_before_the_handler: Option<(Node, String)> = None;
        for link in &chain.links {
            let first = link.arguments.first().copied();
            if link.name == "Mount" {
                if let [path, router] = link.arguments.as_slice()
                    && let Some(path) = reader.path(*path)
                {
                    let below = joined(&prefix, &path);
                    reader.take_in(*router, &below);
                    self.node(reader, *router, &mut Scope::around(below));
                }
            } else if is_a_group(link.name) {
                let path = first.and_then(|first| reader.path(first));
                let below = match &path {
                    Some(path) => joined(&prefix, path),
                    None => prefix.clone(),
                };
                for argument in &link.arguments {
                    let mut scope = scope.clone();
                    for name in names_of_the_parameters(reader, *argument) {
                        scope.by_name.insert(name, below.clone());
                    }
                    self.node(reader, *argument, &mut scope);
                }
                prefix = below;
            } else if link.name == "Path"
                && let Some(first) = first
                && let Some(path) = reader.path(first)
            {
                path_before_the_handler = Some((first, joined(&prefix, &path)));
            } else if let Some((at, path)) = &path_before_the_handler
                && matches!(link.name, "Handler" | "HandlerFunc")
                && let [handler] = link.arguments.as_slice()
            {
                let handler = reader.handler(*handler);
                tell_each(reader, *at, &methods, path, &handler);
            } else if !self.route(reader, base, &prefix, link, &methods) {
                for argument in &link.arguments {
                    // `addUsers(router.Group("/api"))`
                    let given = match is_a_call(*argument) {
                        true => self.prefix_of(reader, *argument, scope),
                        false => scope.by_name.get(reader.text(*argument)).cloned(),
                    };
                    if let Some(prefix) = given {
                        reader.take_in_by_name(link.name, &prefix);
                    }
                    self.node(reader, *argument, scope);
                }
            }
        }
    }

    /// Whether the call is one that adds an address to a router.
    fn route(
        &self,
        reader: &mut Reader,
        base: &str,
        prefix: &str,
        link: &Link,
        methods: &[String],
    ) -> bool {
        let is_of_a_client = last_part(base).to_lowercase().contains("client");
        let asks_another = base == "http" && !link.name.starts_with("Handle");
        if is_of_a_client || asks_another {
            return false;
        }
        let arguments = link.arguments.as_slice();
        let method_of_the_name = match link.name {
            "Any" => Some(String::new()),
            "All" if self.has_a_router_with_names_in_title_case => Some(String::new()),
            name if is_a_method(name) => Some(name.to_string()),
            name if self.has_a_router_with_names_in_title_case
                && is_a_method(&name.to_uppercase())
                && name.starts_with(|letter: char| letter.is_uppercase()) =>
            {
                Some(name.to_uppercase())
            }
            _ => None,
        };
        if let Some(method) = method_of_the_name {
            let [path, handlers @ ..] = arguments else {
                return false;
            };
            let handler = match self.names_the_handler_first {
                true => handlers.first(),
                false => handlers.last(),
            };
            let (Some(told), Some(handler)) = (path_in(reader, *path), handler) else {
                return false;
            };
            if !answers(reader, *handler) {
                return false;
            }
            let handler = reader.handler(*handler);
            reader.tell(*path, &method, joined(prefix, &told), handler);
            return true;
        }
        match (link.name, arguments) {
            ("Handle" | "HandleFunc", [pattern, handler]) => {
                let Some(text) = reader.path(*pattern) else {
                    return false;
                };
                let Some((method, path)) = parted_pattern(&text) else {
                    return false;
                };
                let handler = reader.handler(*handler);
                let path = joined(prefix, path);
                match method {
                    Some(method) => reader.tell(*pattern, method, path, handler),
                    None => tell_each(reader, *pattern, methods, &path, &handler),
                }
                true
            }
            (
                "Handle" | "HandleFunc" | "HandlerFunc" | "Handler" | "Method" | "MethodFunc"
                | "Add" | "Match",
                [chosen, path, handlers @ ..],
            ) if !handlers.is_empty() => {
                let chosen = methods_in(reader, *chosen);
                let are_methods =
                    !chosen.is_empty() && chosen.iter().all(|method| is_a_method(method));
                let handler = match self.names_the_handler_first {
                    true => handlers.first(),
                    false => handlers.last(),
                };
                let (true, Some(told), Some(handler)) =
                    (are_methods, path_in(reader, *path), handler)
                else {
                    return false;
                };
                let handler = reader.handler(*handler);
                tell_each(reader, *path, &chosen, &joined(prefix, &told), &handler);
                true
            }
            _ => false,
        }
    }
}

fn tell_each(reader: &mut Reader, at: Node, methods: &[String], path: &str, handler: &str) {
    if methods.is_empty() {
        reader.tell(at, "", path.to_string(), handler.to_string());
    }
    for method in methods {
        reader.tell(at, method, path.to_string(), handler.to_string());
    }
}

/// `GET` of `"GET"` and of `http.MethodGet`, and those of a list.
fn methods_in(reader: &Reader, node: Node) -> Vec<String> {
    if is_a_name(node) {
        let method = last_part(reader.text(node)).strip_prefix("Method");
        return method.map(str::to_uppercase).into_iter().collect();
    }
    if node.kind().contains("string") {
        return reader.string(node).into_iter().collect();
    }
    named_children(node)
        .into_iter()
        .flat_map(|child| methods_in(reader, child))
        .collect()
}

/// Gives a router whose addresses are behind that of its own.
fn is_a_group(name: &str) -> bool {
    matches!(name, "Group" | "Route" | "Party" | "PathPrefix")
}

/// The path of a route, which is empty for that of a group itself.
fn path_in(reader: &Reader, node: Node) -> Option<String> {
    let path = reader.path(node)?;
    // The gateway to a service of gRPC has its paths in codes, and the service in words.
    let is_a_code = path.starts_with("{pattern_");
    let is_a_path = path.is_empty() || path.starts_with(['/', '{']);
    (is_a_path && !is_a_code).then_some(path)
}

/// `GET` and `/users/{id}` of `GET shop.example/users/{id}`.
fn parted_pattern(pattern: &str) -> Option<(Option<&str>, &str)> {
    let (method, rest) = match pattern.split_once(char::is_whitespace) {
        Some((method, rest)) => (Some(method), rest.trim_start()),
        None => (None, pattern),
    };
    if method.is_some_and(|method| !is_a_method(method)) || rest.contains(char::is_whitespace) {
        return None;
    }
    let path = match rest.starts_with('{') {
        true => rest,
        false => rest.find('/').map(|at| &rest[at..])?,
    };
    Some((method, path.strip_suffix("{$}").unwrap_or(path)))
}

/// Whether it may be a function that answers. A client is given the place for the answer.
fn answers(reader: &Reader, node: Node) -> bool {
    let is_nothing = matches!(reader.text(node), "nil" | "true" | "false");
    !is_nothing && (is_a_name(node) || is_a_call(node) || is_nameless(node))
}

fn names_of_the_parameters(reader: &Reader, function: Node) -> Vec<String> {
    if !is_nameless(function) {
        return Vec::new();
    }
    let parameters = function.child_by_field_name("parameters");
    let parameters = parameters.map(named_children).unwrap_or_default();
    let names = parameters
        .into_iter()
        .filter_map(|parameter| parameter.child_by_field_name("name"));
    names.map(|name| reader.text(name).to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::told_by;

    #[test]
    fn the_routes_of_the_standard_library_are_read() {
        let text = r#"package shop

import "net/http"

const shelfPath = "/shelf"

func routes(mux *http.ServeMux, users *Users) {
	mux.HandleFunc("GET /users/{id}", users.Get)
	mux.HandleFunc("shop.example/users", func(w http.ResponseWriter, r *http.Request) {})
	mux.Handle("POST /users/{$}", authorized(http.HandlerFunc(users.Add)))
	mux.Handle(shelfPath+"/", http.StripPrefix(shelfPath, shelf()))
	http.Handle("/metrics", promhttp.Handler())
	http.Handle("not an address", users)
	mux.HandleFunc(paths.Orders, listOrders)
	gateway.Handle("GET", pattern_Items_Get_0, func(w http.ResponseWriter, r *http.Request) {})
	resp, err := client.Get("/users")
}
"#;
        assert_eq!(
            told_by("go", text),
            [
                "7: GET /users/{id} -> users.Get",
                "8: ANY /users -> ",
                "9: POST /users -> users.Add",
                "10: ANY /shelf -> shelf",
                "11: ANY /metrics -> promhttp.Handler",
                "13: ANY /{Orders} -> listOrders",
            ]
        );
    }

    #[test]
    fn the_routes_of_echo_and_gin_are_read() {
        let text = r#"package shop

import "github.com/labstack/echo/v4"

func RegisterHandlers(router EchoRouter, si ServerInterface, baseURL string) {
	wrapper := ServerInterfaceWrapper{Handler: si}
	router.GET(baseURL+"/v1/items", wrapper.GetV1Items)
	router.DELETE(baseURL+"/v1/items/:id", wrapper.DeleteV1Item, audited)
}

func routes(e *echo.Echo) {
	api := e.Group("/api", audited)
	admin := api.Group("/admin")
	admin.POST("/items", addItem, limited(10))
	api.GET("", index)
	api.Add(http.MethodPut, "/items", putItem)
	e.Match([]string{"GET", "HEAD"}, "/live", func(c echo.Context) error { return nil })
	e.Any("/old", gone)
	client.GET("/items", &found)
	cache.GET("/items", nil)
}
"#;
        assert_eq!(
            told_by("go", text),
            [
                "6: GET /v1/items -> wrapper.GetV1Items",
                "7: DELETE /v1/items/:id -> wrapper.DeleteV1Item",
                "13: POST /api/admin/items -> addItem",
                "14: GET /api -> index",
                "15: PUT /api/items -> putItem",
                "16: GET /live -> ",
                "16: HEAD /live -> ",
                "17: ANY /old -> gone",
            ]
        );
        let text = r#"package shop

import "github.com/gin-gonic/gin"

func routes(r *gin.Engine) {
	v1 := r.Group("/v1")
	{
		v1.GET("/items/:id", audited, getItem)
		v1.Handle("POST", "/items", audited, addItem)
	}
}
"#;
        assert_eq!(
            told_by("go", text),
            [
                "7: GET /v1/items/:id -> getItem",
                "8: POST /v1/items -> addItem"
            ]
        );
    }

    #[test]
    fn the_routes_of_chi_and_gorilla_are_read() {
        let text = r#"package shop

import "github.com/go-chi/chi/v5"

func (s *Server) routes() http.Handler {
	r := chi.NewRouter()
	r.Use(audited)
	r.Route("/api", func(r chi.Router) {
		r.Get("/", s.index)
		r.With(limited).Post("/items", s.addItem)
		r.Route("/items/{id:[0-9]+}", func(items chi.Router) {
			items.Get("/", s.getItem)
			r.Head("/live", s.live)
		})
		r.Mount("/users", s.usersRoutes())
		s.addOrders(r)
	})
	r.Group(func(r chi.Router) {
		r.Method("PUT", "/shelf", s.putShelf)
	})
	return r
}

func (s *Server) usersRoutes() http.Handler {
	r := chi.NewRouter()
	r.Get("/{id}", s.getUser)
	return r
}

func (s *Server) addOrders(router chi.Router) {
	router.Get("/orders", s.listOrders)
}

func ask() {
	http.Get("/items")
	http.Post("/items", "text/plain", text)
}
"#;
        assert_eq!(
            told_by("go", text),
            [
                "8: GET /api -> s.index",
                "9: POST /api/items -> s.addItem",
                "11: GET /api/items/{id} -> s.getItem",
                "12: HEAD /api/live -> s.live",
                "18: PUT /shelf -> s.putShelf",
                "25: GET /api/users/{id} -> s.getUser",
                "30: GET /api/orders -> s.listOrders",
            ]
        );
        let text = r#"package shop

import "github.com/gorilla/mux"

func routes() {
	r := mux.NewRouter()
	api := r.PathPrefix("/api").Subrouter()
	api.HandleFunc("/items", listItems).Methods("GET", http.MethodHead)
	api.Handle("/items", http.HandlerFunc(addItem)).Methods(http.MethodPost)
	app.Router.
		HandleFunc("/live", live).
		Methods("get")
	r.Methods("DELETE").Path("/items/{id}").HandlerFunc(removeItem)
}
"#;
        assert_eq!(
            told_by("go", text),
            [
                "7: GET /api/items -> listItems",
                "7: HEAD /api/items -> listItems",
                "8: POST /api/items -> addItem",
                "10: GET /live -> live",
                "12: DELETE /items/{id} -> removeItem",
            ]
        );
    }
}
