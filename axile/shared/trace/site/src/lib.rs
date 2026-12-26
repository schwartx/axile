//! Borrowed scalar facts shared by the Rust writer, ledger and broker ABI.
//! No registry, strings, source lookup, synchronization or allocation on a hit.
#![no_std]
extern crate alloc;

#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Uint(u64),
    Sint(i64),
    F32(f32),
    F64(f64),
    Str(&'a str),
    Bytes(&'a [u8]),
}

pub trait Scalar {
    const TAG: u8;
    fn borrow(&self) -> Value<'_>;
}

macro_rules! scalars {
    ($($tag:literal $variant:ident($value:ident => $convert:expr) : $($ty:ty),+;)*) => {
        impl Value<'_> {
            pub fn tag(&self) -> u8 {
                match self {
                    Self::Null => 0,
                    $(Self::$variant(_) => $tag,)*
                }
            }
        }
        $($(
            impl Scalar for $ty {
                const TAG: u8 = $tag;
                #[inline(always)]
                fn borrow(&self) -> Value<'_> {
                    let $value = self;
                    Value::$variant($convert)
                }
            }
        )+)*
    };
}

scalars!(
    1 Bool(v => *v) : bool;
    2 Uint(v => *v as u64) : u8,u16,u32,u64,usize;
    3 Sint(v => *v as i64) : i8,i16,i32,i64,isize;
    4 F32(v => *v) : f32;
    5 F64(v => *v) : f64;
    6 Str(v => v) : str, alloc::string::String;
    7 Bytes(v => v) : [u8];
);

// Use the transport's own numeric representation. Enabled by the host only.
#[cfg(feature = "http")]
impl Scalar for http::StatusCode {
    const TAG: u8 = u16::TAG;
    #[inline(always)]
    fn borrow(&self) -> Value<'_> {
        Value::Uint(self.as_u16().into())
    }
}

#[cfg(feature = "tonic")]
impl Scalar for tonic::Code {
    const TAG: u8 = i32::TAG;
    #[inline(always)]
    fn borrow(&self) -> Value<'_> {
        Value::Sint(i32::from(*self).into())
    }
}

impl<T: Scalar + ?Sized> Scalar for &T {
    const TAG: u8 = T::TAG;
    #[inline(always)]
    fn borrow(&self) -> Value<'_> {
        T::borrow(*self)
    }
}
impl<T: Scalar + ?Sized> Scalar for &mut T {
    const TAG: u8 = T::TAG;
    #[inline(always)]
    fn borrow(&self) -> Value<'_> {
        T::borrow(*self)
    }
}
impl<T: Scalar> Scalar for Option<T> {
    const TAG: u8 = T::TAG | 8;
    #[inline(always)]
    fn borrow(&self) -> Value<'_> {
        self.as_ref().map_or(Value::Null, Scalar::borrow)
    }
}

/// Hash the final directory and basename only. The module build determines
/// the namespace. Check collisions when assembling the source/production map.
#[doc(hidden)]
pub const fn site(path: &str, line: u32, column: u32) -> u32 {
    let bytes = path.as_bytes();
    let mut i = bytes.len();
    let mut seen = false;
    while i > 0 {
        if bytes[i - 1] == b'/' || bytes[i - 1] == b'\\' {
            if seen {
                break;
            }
            seen = true;
        }
        i -= 1;
    }
    let mut hash = 2166136261u32;
    while i < bytes.len() {
        let byte = if bytes[i] == b'\\' { b'/' } else { bytes[i] };
        hash = (hash ^ byte as u32).wrapping_mul(16777619);
        i += 1;
    }
    (hash ^ line).wrapping_mul(16777619) ^ column
}

pub const MAX_FIELDS: usize = 31;

/// Compiler-inferred, fixed size signature. Binary tooling can verify the
/// linked sites after stripping symbols. These bytes never go into a record.
#[repr(C)]
pub struct Layout {
    marker: [u8; 8],
    id: [u8; 4],
    count: u8,
    types: [u8; MAX_FIELDS],
}

impl Layout {
    const fn new(id: u32, types: &[u8]) -> Self {
        assert!(id != 0 && types.len() <= MAX_FIELDS);
        let mut layout = Self {
            marker: *b"AX4SIG\xaa\xfd",
            id: id.to_le_bytes(),
            count: types.len() as u8,
            types: [0; MAX_FIELDS],
        };
        let mut i = 0;
        while i < types.len() {
            layout.types[i] = types[i];
            i += 1;
        }
        layout
    }
    pub fn id(&self) -> u32 {
        u32::from_le_bytes(self.id)
    }
    pub fn types(&self) -> &[u8] {
        &self.types[..self.count as usize]
    }
}

pub type Sink = fn(&'static Layout, &[Value<'_>]);

#[doc(hidden)]
pub trait Fields<const ID: u32> {
    const LAYOUT: Layout;
    fn write(self, sink: Sink);
}

macro_rules! fields {
    ($first:ident $($rest:ident)*) => {
        fields!(@impl $first $($rest)*);
        fields!($($rest)*);
    };
    () => {fields!(@impl);};
    (@impl $($name:ident)*) => {
        impl<const ID:u32, $($name:Scalar,)*> Fields<ID> for ($($name,)*) {
            const LAYOUT:Layout=Layout::new(ID,&[$($name::TAG,)*]);
            #[inline(always)]
            #[allow(non_snake_case)]
            fn write(self,sink:Sink) {
                let ($($name,)*)=self;
                // Keep the actual compiler signature available in stripped
                // native modules even under LTO. No per-hit type construction.
                sink(core::hint::black_box(&<Self as Fields<ID>>::LAYOUT),&[$($name.borrow(),)*])
            }
        }
    };
}
fields!(A B C D E F G H I J K L M N O P Q R S T U V W X Y Z AA AB AC AD AE);

#[doc(hidden)]
#[inline(always)]
pub fn record<const ID: u32>(fields: impl Fields<ID>, sink: Sink) {
    fields.write(sink)
}

/// Names are only used by the offline tool. Every expression is evaluated
/// once and borrowed for this call. The enclosing module supplies its sink.
#[macro_export]
#[allow(clippy::crate_in_macro_def)]
macro_rules! trace {
    // A selected set of homogeneous protocol fields. The supplied scalar
    // reader owns the conversion. Only explicitly named keys are borrowed.
    ($get:ident($row:ident) { $($key:ident),+ $(,)? } $(, $($tail:tt)*)?) => {
        $crate::trace!($($key=$get(&$row[stringify!($key)]),)* $($($tail)*)?)
    };
    (@field $name:ident = $value:expr) => { &$value };
    (@field $name:ident $(.$member:ident)*) => { &$name$(.$member)* };
    ($($name:ident $(.$member:ident)* $(= $value:expr)?),* $(,)?) => {{
        $crate::record::<{ $crate::site(file!(),line!(),column!()) }>(
            ($($crate::trace!(@field $name $(.$member)* $(= $value)?),)*), crate::trace_sink)
    }};
}
