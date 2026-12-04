//! The members a flattened struct buffers: only those that it, its bases or
//! its union branches name, so that an unknown member, which a peer such as
//! an untrusted guest agent may pad a reply with, is skipped as it is read
//! instead of becoming a `serde_json::Value` tree several times its size.
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

/// The wire names a type decodes from a JSON object. The `qapi` macro
/// implements it for every struct that it expands and for the enums of
/// union branches, which know the members of each of their branches. A
/// type without it, such as a payload written by hand, keeps every member:
/// the expansion asks through [`Probe`], which falls back to [`KnowsAll`].
///
/// One wire name can have several representations in the history of a
/// type: QEMU 9.1 moved `handle` from the members of `SevInfo` into a
/// branch of its union. `takes` says how the type holds the member `wire`
/// of `object`, the object that a struct decodes its flattened fields
/// from, so that the struct's own field leaves the member to a flattened
/// field that has it in the release that decoding reads the object as
/// ([`take_member`]). A union branch enum answers for the branch whose
/// wire tag is `branch`, and a struct with a union for the branch that
/// `object` selects.
#[doc(hidden)]
pub trait QapiMembers {
    fn knows(wire: &str) -> bool;
    fn takes(
        wire: &str,
        branch: Option<&str>,
        object: &Map<String, Value>,
    ) -> Takes;
}

/// How a type holds a member of the object that it decodes, the strongest
/// claim last.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Takes {
    /// Not at all: it has no member of the name in the release that
    /// decoding reads the object as, the scoped version or unscoped the
    /// newest release.
    Nothing,
    /// Not known: a type written by hand does not name its members.
    Unknown,
    /// With every member that the struct's own fields leave: a free-form
    /// map of JSON values.
    Rest,
    /// As a member of that release.
    Member,
}

impl<T: QapiMembers + ?Sized> QapiMembers for Box<T> {
    fn knows(wire: &str) -> bool {
        T::knows(wire)
    }

    fn takes(
        wire: &str,
        branch: Option<&str>,
        object: &Map<String, Value>,
    ) -> Takes {
        T::takes(wire, branch, object)
    }
}

impl<T: QapiMembers> QapiMembers for Option<T> {
    fn knows(wire: &str) -> bool {
        T::knows(wire)
    }

    fn takes(
        wire: &str,
        branch: Option<&str>,
        object: &Map<String, Value>,
    ) -> Takes {
        T::takes(wire, branch, object)
    }
}

/// Scalar branch payloads, which only the `data` member of a historical
/// simple union holds.
macro_rules! no_members {
    ($($ty:ty),*) => {
        $(impl QapiMembers for $ty {
            fn knows(_: &str) -> bool {
                false
            }

            fn takes(
                _: &str,
                _: Option<&str>,
                _: &Map<String, Value>,
            ) -> Takes {
                Takes::Nothing
            }
        })*
    };
}
no_members!(bool, i8, i16, i32, i64, u8, u16, u32, u64, f32, f64, String);

/// Free-form maps, such as the `arguments` of a `gen: false` command, hold
/// every member that the struct's own fields leave. Only a map of JSON
/// values does, which holds a member of any type: a map of another type
/// is a type written by hand, which keeps what it had.
macro_rules! free_form {
    ($(($($generics:tt)*) $ty:ty),*) => {
        $(impl<$($generics)*> QapiMembers for $ty {
            fn knows(_: &str) -> bool {
                true
            }

            fn takes(
                _: &str,
                _: Option<&str>,
                _: &Map<String, Value>,
            ) -> Takes {
                Takes::Rest
            }
        })*
    };
}
free_form!(
    () Map<String, Value>,
    () std::collections::BTreeMap<String, Value>,
    (S) std::collections::HashMap<String, Value, S>
);

/// Asks whether `T` knows a wire name, at a call site where `T` is a
/// concrete type: `(&Probe::<T>::NEW).knows(wire)` with [`KnowsSome`] and
/// [`KnowsAll`] in scope takes `T`'s [`QapiMembers`] when it has one, and
/// otherwise keeps every member; `takes` asks the same way, and a type
/// without [`QapiMembers`] answers [`Takes::Unknown`]. The receiver's
/// type, `&Probe<T>`, is the
/// `&self` of [`KnowsSome`]'s impl for `Probe<T>`, which method resolution
/// tries first and which applies when `T: QapiMembers`; [`KnowsAll`]'s
/// impl for `&Probe<T>` takes `&&Probe<T>`, which resolution reaches only
/// by auto-referencing, when the first does not apply. A receiver of
/// another type would pick one impl for every `T`: the test
/// `a_union_knows_its_members_and_each_branch_s` fails if it is
/// [`KnowsAll`].
#[doc(hidden)]
pub struct Probe<T: ?Sized>(std::marker::PhantomData<T>);

impl<T: ?Sized> Probe<T> {
    pub const NEW: Self = Probe(std::marker::PhantomData);
}

#[doc(hidden)]
pub trait KnowsSome {
    fn knows(&self, wire: &str) -> bool;
    fn takes(
        &self,
        wire: &str,
        branch: Option<&str>,
        object: &Map<String, Value>,
    ) -> Takes;
}

impl<T: QapiMembers + ?Sized> KnowsSome for Probe<T> {
    fn knows(&self, wire: &str) -> bool {
        T::knows(wire)
    }

    fn takes(
        &self,
        wire: &str,
        branch: Option<&str>,
        object: &Map<String, Value>,
    ) -> Takes {
        T::takes(wire, branch, object)
    }
}

#[doc(hidden)]
pub trait KnowsAll {
    fn knows(&self, _wire: &str) -> bool {
        true
    }

    fn takes(
        &self,
        _wire: &str,
        _branch: Option<&str>,
        _object: &Map<String, Value>,
    ) -> Takes {
        Takes::Unknown
    }
}

impl<T: ?Sized> KnowsAll for &Probe<T> {}

/// How the flattened bases of a struct, and the branch of its union, hold
/// a member of an object.
type FlattenedTakes<'a> =
    dyn Fn(&str, &Map<String, Value>) -> (Takes, Takes) + 'a;

/// The value of the member `wire` of `object` for the struct's own field
/// of that name, where the field decodes it. `selected` says whether the
/// field is one of the release that decoding reads the object as, and
/// `takes` how the struct's flattened bases and the branch of its union
/// hold the member.
///
/// Such a field decodes the member. A field of another release decodes
/// it when no flattened field holds it as a member or as the rest, so
/// that a recorded or newer reply stays readable; otherwise the member
/// stays in `object`, which the flattened fields decode.
///
/// A member that the field decodes leaves `object`, so no base decodes
/// it. The branch still does where it has a member of the name itself,
/// which no release has beside the struct's, and where it was written
/// by hand and so decodes the whole object: `kept` holds those members
/// for the branch alone. Bases and branches saw the same before the
/// fields left any member to them.
#[doc(hidden)]
pub fn take_member(
    object: &mut Map<String, Value>,
    kept: &mut Map<String, Value>,
    wire: &str,
    selected: bool,
    takes: &FlattenedTakes<'_>,
) -> Option<Value> {
    if !object.contains_key(wire) {
        return None;
    }
    let (bases, branch) = takes(wire, object);
    if !selected && bases.max(branch) > Takes::Unknown {
        return None;
    }
    let value = object.remove(wire)?;
    if matches!(branch, Takes::Member | Takes::Unknown) {
        kept.insert(wire.to_owned(), value.clone());
    }
    Some(value)
}

/// The members of the JSON object that `deserializer` holds that `knows`
/// names, in a map; the others are skipped unparsed. Anything but an object
/// fails with "`name`: expected an object, found ...".
#[doc(hidden)]
pub fn deserialize_object<'de, D: Deserializer<'de>>(
    deserializer: D,
    name: &'static str,
    knows: fn(&str) -> bool,
) -> Result<Map<String, Value>, D::Error> {
    deserializer.deserialize_any(Object { name, knows })
}

struct Object {
    name: &'static str,
    knows: fn(&str) -> bool,
}

impl Object {
    fn not_object<E: de::Error>(&self, found: impl fmt::Display) -> E {
        E::custom(format_args!(
            "{}: expected an object, found {}",
            self.name,
            ::qapi::__private::Bounded(&found)
        ))
    }
}

impl<'de> Visitor<'de> for Object {
    type Value = Map<String, Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} as an object", self.name)
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut access: A,
    ) -> Result<Self::Value, A::Error> {
        let mut map = Map::new();
        while let Some(key) =
            access.next_key::<::qapi::__private::Key<'de>>()?
        {
            if (self.knows)(key.as_str()) {
                let value = access.next_value::<Value>()?;
                map.insert(key.0.into_owned(), value);
            } else {
                access.next_value::<IgnoredAny>()?;
            }
        }
        Ok(map)
    }

    fn visit_seq<A: de::SeqAccess<'de>>(
        self,
        mut access: A,
    ) -> Result<Self::Value, A::Error> {
        // Skipped like an unknown member: only its kind is shown.
        while access.next_element::<IgnoredAny>()?.is_some() {}
        Err(self.not_object("an array"))
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Err(self.not_object(Value::Bool(v)))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Err(self.not_object(Value::from(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Err(self.not_object(Value::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Err(self.not_object(Value::from(v)))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Err(self.not_object(format_args!("{v:?}")))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Err(self.not_object(Value::Null))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Err(self.not_object(Value::Null))
    }
}
