use std::fmt::Debug;

/// Small category with explicit objects and fallible morphism composition.
///
/// Models typed morphism pipelines such as Kleisli arrows and onion routing
/// compositions where sequential composition `f ⋙ g` is defined when
/// `f.codomain() == g.domain()` and any protocol-specific bounds hold.
///
/// Law (Domain/Codomain): `identity(x).domain() == x` and `identity(x).codomain() == x`.
///
/// Law (Left Identity): `identity(f.domain()).try_compose(f) == Ok(f)`.
///
/// Law (Right Identity): `f.try_compose(identity(f.codomain())) == Ok(f)`.
///
/// Law (Typing): if `f.codomain() != g.domain()`, then `f.try_compose(g)` is `Err`.
///
/// Law (Associativity): whenever both `(f ⋙ g) ⋙ h` and `f ⋙ (g ⋙ h)` are
/// defined, they are equal.
pub trait Category: Sized {
    /// Object (type/vertex) of the category.
    type Object: Clone + Eq;

    /// Error returned when two morphisms cannot be composed.
    type Error;

    /// Return the domain (input object) of this morphism.
    fn domain(&self) -> Self::Object;

    /// Return the codomain (output object) of this morphism.
    fn codomain(&self) -> Self::Object;

    /// Return the identity morphism on `object`.
    fn identity(object: Self::Object) -> Self;

    /// Sequentially compose `self ⋙ next` (apply `self`, then `next`).
    fn try_compose(self, next: Self) -> Result<Self, Self::Error>;
}

/// Assert the category laws (identity, typing discipline, and associativity)
/// for a representative finite sample of morphisms.
pub fn assert_category_laws<M>(morphisms: &[M])
where
    M: Category + Clone + Eq + Debug,
    M::Object: Debug,
    M::Error: Debug,
{
    for f in morphisms {
        let id_dom = M::identity(f.domain());
        let id_cod = M::identity(f.codomain());

        assert_eq!(id_dom.domain(), f.domain());
        assert_eq!(id_dom.codomain(), f.domain());
        assert_eq!(id_cod.domain(), f.codomain());
        assert_eq!(id_cod.codomain(), f.codomain());

        let left_id = id_dom.try_compose(f.clone());
        assert!(
            matches!(&left_id, Ok(res) if res == f),
            "left identity violated for {f:?}: got {left_id:?}"
        );

        let right_id = f.clone().try_compose(id_cod);
        assert!(
            matches!(&right_id, Ok(res) if res == f),
            "right identity violated for {f:?}: got {right_id:?}"
        );

        for g in morphisms {
            let fg = f.clone().try_compose(g.clone());
            if f.codomain() != g.domain() {
                assert!(
                    fg.is_err(),
                    "mismatched composition succeeded: {f:?} ⋙ {g:?} -> {fg:?}"
                );
                continue;
            }
            if let Ok(ref fg_val) = fg {
                assert_eq!(fg_val.domain(), f.domain());
                assert_eq!(fg_val.codomain(), g.codomain());

                for h in morphisms {
                    let gh = g.clone().try_compose(h.clone());
                    if let Ok(gh_val) = gh {
                        let lhs = fg_val.clone().try_compose(h.clone());
                        let rhs = f.clone().try_compose(gh_val);
                        assert_eq!(lhs.is_ok(), rhs.is_ok());
                        if let (Ok(l), Ok(r)) = (lhs, rhs) {
                            assert_eq!(l, r);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Toy path morphism in a 3-object free category `{0, 1, 2}`.
    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Path {
        from: u8,
        to: u8,
        edges: Vec<u8>,
    }

    impl Category for Path {
        type Object = u8;
        type Error = ();

        fn domain(&self) -> u8 {
            self.from
        }

        fn codomain(&self) -> u8 {
            self.to
        }

        fn identity(object: u8) -> Self {
            Self {
                from: object,
                to: object,
                edges: Vec::new(),
            }
        }

        fn try_compose(mut self, next: Self) -> Result<Self, ()> {
            if self.to != next.from {
                return Err(());
            }
            self.edges.extend(next.edges);
            self.to = next.to;
            Ok(self)
        }
    }

    #[test]
    fn free_path_category_satisfies_category_laws() {
        let samples = [
            Path::identity(0),
            Path {
                from: 0,
                to: 1,
                edges: vec![10],
            },
            Path {
                from: 1,
                to: 2,
                edges: vec![20],
            },
            Path {
                from: 2,
                to: 0,
                edges: vec![30],
            },
        ];
        assert_category_laws(&samples);
    }
}
