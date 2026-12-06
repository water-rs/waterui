//! Environment management module for sharing data across views.
//!
//! This module provides functionality for creating and managing environment contexts
//! that can be passed through the view hierarchy. The environment is a type-based
//! key-value store where types serve as unique keys.
//!
//! The main components are:
//! - `Environment`: A store for typed values that can be passed between views
//! - `UseEnv`: A view that allows consuming environment values
//! - `With`: A view that extends the environment with additional values
//! - `Installed`: A view that installs a plugin into its content's environment
//!
//! # Example
//!
//! ```rust
//! use waterui_core::{Environment,env::use_env};
//!
//! // Create an environment with a string value
//! let env = Environment::new().with(String::from("Hello, world!"));
//!
//! // Access the value in a child view
//! // let view = use_env(|env: &Environment| {
//! //     if let Some(message) = env.get::<String>() {
//! //         message
//! //     } else {
//! //         "No message found".to_string()
//! //     }
//! // });
//! ```

use core::{
    any::{Any, TypeId},
    fmt::Debug,
    marker::PhantomData,
};

use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};

/// An `Environment` stores typed contextual values passed from parent views
/// to child views.
///
/// [`insert`](Self::insert) and [`with`](Self::with) replace any earlier
/// entry of the same type, while [`extending`](Self::extending) layers a
/// nearer scope whose prior entries remain visible through
/// [`get_nth`](Self::get_nth).
///
/// # Examples
///
/// ```
/// use waterui_core::Environment;
///
/// let mut env = Environment::new();
/// env.insert(String::from("hello"));
///
/// // Get the value back
/// assert_eq!(env.get::<String>(), Some(&String::from("hello")));
///
/// // Remove the value
/// env.remove::<String>();
/// assert_eq!(env.get::<String>(), None);
/// ```
#[derive(Debug, Clone)]
pub struct Environment {
    state: Rc<EnvironmentState>,
}

#[derive(Debug, Clone)]
enum EnvironmentState {
    Map(BTreeMap<TypeId, Rc<dyn Any>>),
    Overlay {
        parent: Rc<Self>,
        key: TypeId,
        entry: EnvironmentEntry,
    },
}

#[derive(Debug, Clone)]
enum EnvironmentEntry {
    /// Replaces every earlier entry for `key`, leaving only this value visible.
    Replaced(Rc<dyn Any>),
    /// Layers a nearer entry for `key` above earlier ones (`extending`).
    Extended(Rc<dyn Any>),
    /// Removes every earlier entry for `key`.
    Removed,
}

impl MetadataKey for Environment {}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}

use crate::{
    View, components::Metadata, extract::Extractor, metadata::MetadataKey, plugin::Plugin,
};

/// A type-indexed storage container for values in an environment.
///
/// This struct allows storing values of any type `V` indexed by a type key `K`.
#[derive(Debug)]
pub struct Store<K, V> {
    key: PhantomData<K>,
    value: V,
}

impl<K, V> Store<K, V> {
    /// Creates a new store with the given value.
    #[must_use]
    pub const fn new(value: V) -> Self {
        Self {
            key: PhantomData,
            value,
        }
    }

    /// Returns a reference to the stored value.
    #[must_use]
    pub const fn value(&self) -> &V {
        &self.value
    }
}

impl Environment {
    /// Returns a stable identity for this environment overlay chain.
    #[must_use]
    pub fn identity(&self) -> usize {
        Rc::as_ptr(&self.state) as usize
    }

    fn insert_any(&mut self, key: TypeId, value: Rc<dyn Any>) {
        match Rc::get_mut(&mut self.state) {
            Some(EnvironmentState::Map(map)) => {
                map.insert(key, value);
            }
            Some(EnvironmentState::Overlay {
                key: overlay_key,
                entry,
                ..
            }) if *overlay_key == key => {
                *entry = EnvironmentEntry::Replaced(value);
            }
            _ => self.push_overlay(key, EnvironmentEntry::Replaced(value)),
        }
    }

    fn lookup_any_in_state(state: &EnvironmentState, key: TypeId) -> Option<&Rc<dyn Any>> {
        match state {
            EnvironmentState::Map(map) => map.get(&key),
            EnvironmentState::Overlay {
                parent,
                key: overlay_key,
                entry,
            } => {
                if *overlay_key == key {
                    match entry {
                        EnvironmentEntry::Replaced(value) | EnvironmentEntry::Extended(value) => {
                            Some(value)
                        }
                        EnvironmentEntry::Removed => None,
                    }
                } else {
                    Self::lookup_any_in_state(parent.as_ref(), key)
                }
            }
        }
    }

    fn lookup_any(&self, key: TypeId) -> Option<&Rc<dyn Any>> {
        Self::lookup_any_in_state(self.state.as_ref(), key)
    }

    fn push_overlay(&mut self, key: TypeId, entry: EnvironmentEntry) {
        self.state = Rc::new(EnvironmentState::Overlay {
            parent: self.state.clone(),
            key,
            entry,
        });
    }

    fn extend_from_state(&mut self, state: &EnvironmentState) {
        match state {
            EnvironmentState::Map(map) => {
                for (key, value) in map {
                    self.insert_any(*key, value.clone());
                }
            }
            EnvironmentState::Overlay { parent, key, entry } => {
                self.extend_from_state(parent.as_ref());
                self.push_overlay(*key, entry.clone());
            }
        }
    }

    fn collect_matches_in_state<'a, T: 'static>(
        state: &'a EnvironmentState,
        matches: &mut Vec<&'a T>,
    ) {
        match state {
            EnvironmentState::Map(map) => {
                if let Some(value) = map.get(&TypeId::of::<T>()) {
                    matches.push(value.downcast_ref::<T>().expect(
                        "an environment entry keyed by TypeId::of::<T>() holds a value of type T",
                    ));
                }
            }
            EnvironmentState::Overlay { parent, key, entry } => {
                if *key != TypeId::of::<T>() {
                    Self::collect_matches_in_state(parent.as_ref(), matches);
                    return;
                }
                match entry {
                    EnvironmentEntry::Replaced(value) => matches
                        .push(value.downcast_ref::<T>().expect(
                        "an environment entry keyed by TypeId::of::<T>() holds a value of type T",
                    )),
                    EnvironmentEntry::Extended(value) => {
                        Self::collect_matches_in_state(parent.as_ref(), matches);
                        matches.push(value.downcast_ref::<T>().expect(
                            "an environment entry keyed by TypeId::of::<T>() holds a value of type T",
                        ));
                    }
                    EnvironmentEntry::Removed => {}
                }
            }
        }
    }

    /// Creates a new empty environment.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Rc::new(EnvironmentState::Map(BTreeMap::new())),
        }
    }

    /// Stores a value in the environment indexed by type `K`.
    ///
    /// # Arguments
    /// * `value` - The value to store
    #[must_use]
    pub fn store<K: 'static, V: 'static>(mut self, value: V) -> Self {
        self.insert(Store {
            key: PhantomData::<K>,
            value,
        });
        self
    }

    /// Queries for a value in the environment indexed by type `K`.
    ///
    /// # Returns
    /// An optional reference to the stored value
    #[must_use]
    pub fn query<K: 'static, V: 'static>(&self) -> Option<&V> {
        self.get::<Store<K, V>>().map(|s| &s.value)
    }

    /// Installs a plugin into the environment.
    ///
    /// Plugins can register values or modifiers that will be available to all views.
    pub fn install(&mut self, plugin: impl Plugin) -> &mut Self {
        plugin.install(self);
        self
    }

    /// Inserts a value into the environment.
    ///
    /// If a value of the same type already exists, it will be replaced.
    pub fn insert<T: 'static>(&mut self, value: T) {
        let key = TypeId::of::<T>();
        let value = Rc::new(value) as Rc<dyn Any>;
        self.insert_any(key, value);
    }

    /// Removes a value from the environment by its type.
    pub fn remove<T: 'static>(&mut self) {
        let key = TypeId::of::<T>();
        match Rc::get_mut(&mut self.state) {
            Some(EnvironmentState::Map(map)) => {
                map.remove(&key);
            }
            Some(EnvironmentState::Overlay {
                key: overlay_key,
                entry,
                ..
            }) if *overlay_key == key => {
                *entry = EnvironmentEntry::Removed;
            }
            _ => self.push_overlay(key, EnvironmentEntry::Removed),
        }
    }

    /// Adds a value to the environment and returns the modified environment.
    ///
    /// This is a consuming builder for chaining multiple additions. Use
    /// [`insert`](Self::insert) to mutate an environment in place.
    #[must_use]
    pub fn with<T: 'static>(mut self, value: T) -> Self {
        self.insert(value);
        self
    }

    /// Returns a new environment that overlays a value on top of the current state.
    ///
    /// This is an O(1) operation backed by structural sharing and avoids copying
    /// the underlying map.
    #[must_use]
    pub fn extending<T: 'static>(&self, value: T) -> Self {
        Self {
            state: Rc::new(EnvironmentState::Overlay {
                parent: self.state.clone(),
                key: TypeId::of::<T>(),
                entry: EnvironmentEntry::Extended(Rc::new(value) as Rc<dyn Any>),
            }),
        }
    }

    /// Retrieves a reference to a value from the environment by its type.
    ///
    /// Returns `None` if no value of the requested type exists.
    ///
    /// # Panics
    ///
    /// This function will panic if a value of the requested type exists in the environment,
    /// but the stored value cannot be downcast to the requested type. This should never happen
    /// if only `insert` and `with` are used to add values.
    #[must_use]
    #[allow(clippy::coerce_container_to_any)]
    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.lookup_any(TypeId::of::<T>()).map(|v| {
            v.downcast_ref::<T>()
                .expect("an environment entry keyed by TypeId::of::<T>() holds a value of type T")
        })
    }

    /// Retrieves the `index`-th visible value of type `T`, counting from the
    /// nearest (most recently overlaid) value outwards.
    ///
    /// `get_nth(0)` therefore always agrees with [`get`](Self::get).
    ///
    /// This is primarily used by action extractors to support repeated
    /// same-typed [`crate::extract::State`] values in a single handler, and
    /// nearest-first is what gives those handlers positional correspondence:
    /// `.state(&a).state(&b)` wraps `b` outermost, so `b`'s overlay is applied
    /// first and `a` ends up nearest — and `a` is what the first `State<T>`
    /// handler parameter must bind to.
    #[must_use]
    pub fn get_nth<T: 'static>(&self, index: usize) -> Option<&T> {
        let mut matches = Vec::new();
        Self::collect_matches_in_state(self.state.as_ref(), &mut matches);
        matches.into_iter().nth_back(index)
    }

    /// Retrieves a reference to a value from the environment by its type,
    /// inserting a new value if it does not already exist.
    ///
    /// The new value is created by calling the provided closure `f`.
    ///
    /// # Panics
    ///
    /// Panics if insertion succeeds but the inserted value cannot be retrieved
    /// back as `T`, which indicates a corrupted environment entry.
    #[must_use]
    pub fn get_or_insert_with<T: 'static, F: FnOnce() -> T>(&mut self, f: F) -> &T {
        if self.lookup_any(TypeId::of::<T>()).is_none() {
            self.insert(f());
        }
        self.get::<T>()
            .expect("a value inserted into the environment is visible to the next lookup")
    }

    /// Extracts a value from the environment using the `Extractor` trait.
    ///
    /// This is a convenience method for extracting values that implement `Extractor`.
    ///
    /// # Errors
    ///
    /// Returns an error if extraction fails (e.g., value not found).
    pub fn extract<T: Extractor>(&self) -> Result<T, anyhow::Error> {
        T::extract(self)
    }

    /// Replays this environment's overlays on top of `parent`.
    ///
    /// This preserves repeated same-typed overlay entries instead of collapsing
    /// them into a single visible value.
    #[must_use]
    pub fn layered_on(&self, parent: &Self) -> Self {
        let mut layered = parent.clone();
        layered.extend_from_state(self.state.as_ref());
        layered
    }
}

/// A view that provides access to the environment.
///
/// `UseEnv` allows child views to access values stored in the environment
/// through a handler function.
#[derive(Debug, Clone)]
pub struct UseEnv<F> {
    handler: F,
}

impl<F> UseEnv<F> {
    /// Creates a new `UseEnv` with the provided handler.
    #[must_use]
    pub const fn new(handler: F) -> Self {
        Self { handler }
    }
}

/// Creates a view that can access the environment.
///
/// This function takes a closure that receives a value extracted from the environment
/// and returns a view. The closure parameter type must implement `Extractor`.
///
/// # Example
///
/// ```
/// use nami::Binding;
/// use waterui_core::{State, env::use_env, raw_view};
///
/// // A leaf view that keeps the binding rather than reading it, so the value
/// // stays reactive.
/// struct Counter(Binding<i32>);
/// raw_view!(Counter);
///
/// // Extract one value from the environment.
/// let view = use_env(|State(count): State<Binding<i32>>| Counter(count));
///
/// // Extract several at once with a tuple.
/// let pair = use_env(|(State(count), State(step)): (State<Binding<i32>>, State<Binding<i32>>)| {
///     let _ = step;
///     Counter(count)
/// });
/// ```
///
/// # Missing values
///
/// When [`Extractor::extract`] fails for `E`, the closure does not run: a
/// debug build panics and a release build logs the failure through
/// [`contract_violation!`](crate::contract_violation), and the view renders
/// nothing. Take `Option<E>` to handle an absent value in the closure.
#[must_use]
pub fn use_env<E, V, F>(f: F) -> UseEnv<impl FnOnce(&Environment) -> Option<V>>
where
    E: Extractor,
    V: View,
    F: FnOnce(E) -> V + 'static,
{
    UseEnv::new(move |env: &Environment| match E::extract(env) {
        Ok(extracted) => Some(f(extracted)),
        Err(error) => {
            crate::contract_violation!(
                "failed to extract `{}` from environment: {error}",
                core::any::type_name::<E>()
            );
            None
        }
    })
}

impl<V, F> View for UseEnv<F>
where
    V: View,
    F: FnOnce(&Environment) -> V + 'static,
{
    fn body(self, env: &Environment) -> impl View {
        (self.handler)(env)
    }
}

/// A view that extends the environment with an additional value.
///
/// `With` wraps a child view and provides an extended environment that
/// includes a new value of type `T`.
#[derive(Debug, Clone)]
pub struct With<V, T> {
    content: V,
    value: T,
}

impl<V: View, T: 'static> With<V, T> {
    /// Creates a new `With` view that wraps the provided content and adds
    /// the given value to the environment for all child views.
    pub const fn new(content: V, value: T) -> Self {
        Self { content, value }
    }
}

/// Wraps a view and provides an extended environment value.
pub const fn with<V: View, T: 'static>(view: V, value: T) -> With<V, T> {
    With::new(view, value)
}

impl<V: View, T: 'static> View for With<V, T> {
    fn body(self, env: &Environment) -> impl View {
        let env = env.extending(self.value);
        Metadata::new(self.content, env)
    }
}

/// A view that installs a [`Plugin`] into the environment of its content.
///
/// The plugin is installed into a copy of the parent environment when the view
/// renders, so it applies to the content's subtree only. Like [`With`],
/// `Installed` is transparent for layout and reports its content's stretch
/// axis.
#[derive(Debug, Clone)]
pub struct Installed<V, P> {
    content: V,
    plugin: P,
}

impl<V: View, P: Plugin> Installed<V, P> {
    /// Creates a view that installs `plugin` into the environment of `content`.
    pub const fn new(content: V, plugin: P) -> Self {
        Self { content, plugin }
    }
}

impl<V: View, P: Plugin> View for Installed<V, P> {
    fn body(self, env: &Environment) -> impl View {
        let mut env = env.clone();
        self.plugin.install(&mut env);
        Metadata::new(self.content, env)
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;
    use crate::extract::State;

    #[test]
    fn extending_reuses_parent_state_via_overlay() {
        let mut base = Environment::new();
        base.insert(7_u32);
        let parent_state = base.state.clone();

        let extended = base.extending(11_u64);
        match extended.state.as_ref() {
            EnvironmentState::Overlay { parent, key, entry } => {
                assert!(Rc::ptr_eq(parent, &parent_state));
                assert_eq!(*key, TypeId::of::<u64>());
                match entry {
                    EnvironmentEntry::Extended(value) => {
                        assert_eq!(value.downcast_ref::<u64>(), Some(&11_u64));
                    }
                    EnvironmentEntry::Replaced(_) => {
                        panic!("extending must create an Extended overlay");
                    }
                    EnvironmentEntry::Removed => {
                        panic!("overlay entry unexpectedly removed");
                    }
                }
            }
            EnvironmentState::Map(_) => panic!("extending must create overlay state"),
        }
    }

    #[test]
    fn get_nth_counts_from_the_nearest_overlay_outwards() {
        let env = Environment::new()
            .extending(1_i32)
            .extending(2_i32)
            .extending(3_i32);

        assert_eq!(env.get_nth::<i32>(0), Some(&3_i32));
        assert_eq!(env.get_nth::<i32>(1), Some(&2_i32));
        assert_eq!(env.get_nth::<i32>(2), Some(&1_i32));
        assert_eq!(env.get_nth::<i32>(3), None);
    }

    #[test]
    fn get_nth_zero_agrees_with_get() {
        let env = Environment::new().extending(1_i32).extending(2_i32);

        assert_eq!(env.get_nth::<i32>(0), env.get::<i32>());
    }

    #[test]
    fn use_env_runs_the_closure_with_the_extracted_value() {
        let seen = alloc::rc::Rc::new(core::cell::Cell::new(0_u8));
        let view = use_env({
            let seen = alloc::rc::Rc::clone(&seen);
            move |State(value): State<u8>| seen.set(value)
        });
        let mut env = Environment::new();
        env.insert(State(5_u8));

        let _ = View::body(view, &env);

        assert_eq!(seen.get(), 5);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "failed to extract")]
    fn use_env_reports_a_missing_value_in_debug() {
        let _ = View::body(use_env(|State(_): State<u8>| ()), &Environment::new());
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn use_env_skips_the_closure_for_a_missing_value_in_release() {
        let ran = alloc::rc::Rc::new(core::cell::Cell::new(false));
        let view = use_env({
            let ran = alloc::rc::Rc::clone(&ran);
            move |State(_): State<u8>| ran.set(true)
        });

        let _ = View::body(view, &Environment::new());

        assert!(!ran.get());
    }

    #[test]
    fn deep_overlay_chain_preserves_parent_visibility() {
        let mut env = Environment::new();
        env.insert(String::from("root"));
        let env = env.extending(3_i32).extending(true).extending(9_u8);

        assert_eq!(env.get::<String>(), Some(&String::from("root")));
        assert_eq!(env.get::<i32>(), Some(&3_i32));
        assert_eq!(env.get::<bool>(), Some(&true));
        assert_eq!(env.get::<u8>(), Some(&9_u8));
    }

    #[test]
    fn with_consumes_and_chains_on_a_temporary() {
        let env = Environment::new().with(String::from("hello")).with(42_u32);

        assert_eq!(env.get::<String>(), Some(&String::from("hello")));
        assert_eq!(env.get::<u32>(), Some(&42_u32));
    }

    #[test]
    fn insert_replaces_regardless_of_clone_or_overlay_chain() {
        use crate::extract::ExtractionState;

        let mut unique = Environment::new().with(State(1_i32));
        unique.insert(State(2_i32));

        let mut shared = Environment::new().with(State(1_i32));
        let preserved_clone = shared.clone();
        shared.insert(State(2_i32));

        let mut overlaid_other = Environment::new().with(State(1_i32)).extending(true);
        overlaid_other.insert(State(2_i32));

        let mut overlaid_same = Environment::new()
            .extending(State(1_i32))
            .extending(State(2_i32));
        overlaid_same.insert(State(3_i32));

        assert_eq!(preserved_clone.get_nth::<State<i32>>(0), Some(&State(1)));
        for env in [&unique, &shared, &overlaid_other] {
            assert_eq!(env.get_nth::<State<i32>>(0), Some(&State(2)));
            assert_eq!(env.get_nth::<State<i32>>(1), None);
            let mut extraction = ExtractionState::default();
            assert_eq!(
                State::<i32>::extract_from_action(env, &mut extraction).expect("first state"),
                State(2)
            );
            assert!(State::<i32>::extract_from_action(env, &mut extraction).is_err());
        }

        assert_eq!(overlaid_same.get_nth::<State<i32>>(0), Some(&State(3)));
        assert_eq!(overlaid_same.get_nth::<State<i32>>(1), None);

        let extended_after_insert = shared.extending(State(4_i32));
        assert_eq!(
            extended_after_insert.get_nth::<State<i32>>(0),
            Some(&State(4))
        );
        assert_eq!(
            extended_after_insert.get_nth::<State<i32>>(1),
            Some(&State(2))
        );
        assert_eq!(extended_after_insert.get_nth::<State<i32>>(2), None);
    }

    #[test]
    fn layered_on_preserves_insert_replacement_and_extending_positions() {
        let parent = Environment::new().extending(1_i32);

        let unique_insert = Environment::new().with(2_i32);
        let mut shared_insert = Environment::new();
        let _keep = shared_insert.clone();
        shared_insert.insert(2_i32);

        for child in [&unique_insert, &shared_insert] {
            let layered = child.layered_on(&parent);
            assert_eq!(layered.get_nth::<i32>(0), Some(&2_i32));
            assert_eq!(layered.get_nth::<i32>(1), None);
        }

        let layered_extended = Environment::new().extending(2_i32).layered_on(&parent);
        assert_eq!(layered_extended.get_nth::<i32>(0), Some(&2_i32));
        assert_eq!(layered_extended.get_nth::<i32>(1), Some(&1_i32));
        assert_eq!(layered_extended.get_nth::<i32>(2), None);
    }
}
