use std::path::PathBuf;

use anyhow::Result;
use semantic_index::routes::{Address, Route, handler_of};
use semantic_index::symbols::Symbols;

use crate::SymbolIndex;

/// The addresses that the programs of a project answer, to be asked for away from the
/// foreground thread.
#[derive(Clone)]
pub struct RoutesOfTheProject {
    kept_at: PathBuf,
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteOfAFile {
    /// From the root of the project.
    pub file: String,
    pub route: Route,
}

/// A line of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub path: PathBuf,
    /// Zero-based.
    pub row: u32,
}

impl SymbolIndex {
    /// Nothing before the first reading of the project has begun.
    pub fn routes(&self) -> Option<RoutesOfTheProject> {
        Some(RoutesOfTheProject {
            kept_at: self.kept_at.clone()?,
            root: self.root.clone(),
        })
    }
}

impl RoutesOfTheProject {
    pub fn all(&self) -> Result<Vec<RouteOfAFile>> {
        let routes = Symbols::open_for_reading(&self.kept_at)?.every_route()?;
        let routes = routes.into_iter();
        Ok(routes
            .map(|(file, route)| RouteOfAFile { file, route })
            .collect())
    }

    /// Where the requests to an address are answered: one place, or several that are as near
    /// to it.
    pub fn answering(&self, address: &Address) -> Result<Vec<Place>> {
        let mut near: Vec<_> = self
            .all()?
            .into_iter()
            .filter_map(|one| Some((address.distance_to(&one.route)?, one)))
            .collect();
        near.sort_by_key(|(distance, _)| *distance);
        let nearest = near.first().map(|(distance, _)| *distance);
        let mut places = Vec::new();
        for (distance, one) in &near {
            if Some(*distance) != nearest {
                break;
            }
            let place = self.place_of(one)?;
            if !places.contains(&place) {
                places.push(place);
            }
        }
        Ok(places)
    }

    /// Where the function is that answers, or the address itself where that has no name.
    pub fn place_of(&self, one: &RouteOfAFile) -> Result<Place> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        let handler = store.in_one_reading(|store| handler_of(store, &one.file, &one.route))?;
        Ok(match handler {
            Some(handler) => Place {
                path: self.root.join(&handler.path),
                row: handler.line.saturating_sub(1),
            },
            None => self.told_at(one),
        })
    }

    pub fn told_at(&self, one: &RouteOfAFile) -> Place {
        Place {
            path: self.root.join(&one.file),
            row: one.route.row,
        }
    }
}
