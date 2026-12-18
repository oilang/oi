---
id: syntax
aliases: []
tags: []
---
# [[Oi|../]]
> NOTE: I wrote this file in Obsidian. It craps out and looks like poo in Neovim because of comments with markdown.

```oi
## comments

# Single line comments
# (can be stacked)

#{ Block comments
	#{ (can be nested) }#
}#

## Doc comments.
##
## # support markdown
## ```
## # code block language defaults to Oi
## ```


# Inline doc comments
fn move(##{in tiles}## dist: i32) {}

## modules

#{
	- directory == module
	- every .oi file in the dir contributes to the module
	- modules looks for single adjacent files if no folder exists (`use foo` finds `./foo.oi`)
	- no mod/index files are needed, so `mod.oi` is merely a file
	- a subdir is a submodule: `raylib/math/` is `raylib.math`, named by its dir
	- importing a parent reaches its submodules, `use raylib` then `raylib.math.lerp(a, b)`
	- as the entry, a dir runs its `main.oi` when present (siblings are modules for `use`), else each file is an entry
	- `core` is a root too: `use core.math`, a local `math/` still wins for bare `use math`
	- an `oi.toml` names the package
}#

# optional header, the module is named by its dir
# when present every file in the dir must agree
module module_name

# imports are dot-separated paths
use os
use fs.stream

# selective imports
use os.{ input }
use fs.{ stream, sock :: socket }

# import aliases
# `use` is an expression, and thus it may be bound
mysha256 :: use hash.sha256

# `with use` globs a module's names into this file
with use math
with m :: use math

# use has block scope
area :: fn(r: float) float {
	use math.{ pi }
	pi * r * r
}

# a `comp if` lands only the taken branch
comp if BUILD_OS == :windows {
	use win32
	exe :: ".exe"
} else {
	use posix
	exe :: ""
}
os :: comp if BUILD_OS == :windows { use win32 } else { use posix }

# visibility

# expressions can be made public with a `pub` modifier

# re-export modules
pub use math

# definitions
pub quack :: fn() string { "quack!" }
pub Foo :: struct { bar: bool }
pub foo :: Foo.{ true }
pub strange :: "dr strange love"

# a module level `:=` is a static binding
count := 0
# a public static is readable outside its module, but only writable within
pub tally := 0

## FFI

# `foreign` binds a value that lives outside the program
oi_str_contains : fn(s: string, sub: string) bool : foreign
oi_panic : fn(msg: string) int : foreign
errno : i32 : foreign

# `@link` names the library to load and/or the symbol to bind
@link.{"z"}
zlibVersion : fn() cstr : foreign
@link.{"z", name = "zlibVersion"}
version : fn() cstr : foreign

# `ptr` is an untyped address
# `unsafe` is required for reaching through pointers and calling `foreign` fns
memset : fn(p: ptr, c: int, n: usize) : foreign
unsafe memset(buf.ptr, 0, 4)
assert!(unsafe { "hello".ptr.offset(1).string(2) } == "el")
# a `ptr` casts to `cstr` when it holds a NUL-terminated string
home :: unsafe cstr.(getenv("HOME")).str()

# `@unsafe` colors a function and callers need to use it
@unsafe
first :: fn(p: ptr) i32 { unsafe p.array[i32](1)[0] }

# `@export` makes a fn callable from C
@export
add :: fn(a: int, b: int) int { a + b }
@export.{"godot_init"}
init :: fn(p: ptr) bool { !p.is_null() }

# `@c` lets structs cross C ABI
@c
Header :: struct { tag: u8, len: u32 }
h := unsafe { p.read[Header]() }
unsafe p.write(h)

# `@c` on a fn type is a C fn pointer
# a foreign decl's fn params are implicitly `@c`
# an Oi fn passed as one gets a C ABI shim on the thread's root context
GetProc :: @c fn(name: cstr) ptr
atexit : fn(cb: fn()) i32 : foreign

# a `@c fn` can cast a `ptr`
create : fn(init: @c fn(get: GetProc) bool) ptr : foreign
create(fn(get: GetProc) bool { !get("iface").is_null() })
proc := unsafe { GetProc.(dlsym(lib, "get_proc")) }

## functions

# private within module by default
foo :: fn() {
	print("foo")
}

# use `pub` modifier to make visible to outside modules
pub bar :: fn() {
	print("bar")
}
# `pub(package)` is visible to every module under the same root, hidden outside
pub(package) baz :: fn() {}

# param modifiers

# a plain param is a read-only borrow
# `mut` is an exclusive borrow
# `x = v`/`x := v` is a private mutable copy, but a Drop type is owned, handed over with `move`
pub baz :: fn(mut i: int) {
	i += 2
}

# callsites specify modifiers too
n := 1
baz(mut n)
assert!(n == 3)

# while a mutable variable is lent, nothing else may touch it for the call
# f(mut a, a) # error

# binding grammar

# the binding grammar is a small subset of the full language grammar
# params, struct fields, type params, block binds, and maybe other places all use this same subset

# an untyped name takes the type of the next typed name to its right
area :: fn(w, h: int) int { w * h }

# a grouped default applies to every binding, each param evaluating its own copy at the callsite
pad :: fn(s: string, left, right := " ") string { left + s + right }

# `;` is a grouping barrier
Point :< { scale :: fn(mut self; x, y: int) { ... } }
repeat[T; N, M: int] :: fn(x: T) [N][M]T { ... }

# a name still untyped takes its type from the expected fn type, like `fn(event)` against a `Handler`
# or `Self` as the first param of a fill in a type body
# `self` is just a name, so `fn(self, other: Self)` grouping is valid
Point :< { norm :: fn(this) int { this.x * this.x + this.y * this.y } }

# params are internally the lhs of `(params) := $`, so they naturally support destructuring
dot :: fn((x, y): (int, int)) int { x * x + y * y }

# struct fields group too, with newlines and semicolons acting as a barrier
Color :: struct {
	r, g, b: u8
	a: u8 = 255
}

# block binds group too, zeroed or destructuring the rhs
a, b, c: string
x, y: f64 = 1, 2

# a bind yields its value, so binds chain right-to-left
lo := hi := 0 # essentially `hi := 0; lo := hi`
# a := b := fs.open(path)? # error, the copy into `a` would move a Drop value

# a name list destructures a tuple, and a comma list builds one
q, r := 7 / 2, 7 % 2
q, r = r, q

# `Linear` types never implicitly drop, every path must move it into a consumer
tx := db.begin()
tx.commit() # `commit :: fn(move self)`, and only Tx's own methods may `discard self`
# a plain `defer` may consume it, since it runs on every exit
tx2 := db.begin()
defer tx2.commit()

# implicit return

add :: fn(x: int, y: int) int {
	x + y
}

random_user :: fn() User {
	user := User.{}
	user.name = "I Dunno"
	user
}

# implicit input data

# `$` is the data passed to a function
# `$` inherits mutability from the fn signature

# `$` directly matches the call signature, so it is strongly typed and enforceable by the compiler
single_val :: fn(x: int) {
	assert!(x == $)
}
oneple :: fn(x: int,) {
	assert!(x == $.0)
}
twople :: fn(x: int, y: int) {
	assert!(x == $.0)
	assert!(y == $.1)
}

# named returns

## Bound name is initialized as a mutable zero-value of the specified return type.
## I feel like it's ergonomic and not too magical, but maybe others will disagree.
##
## Although Oi looks like V and in turn Go, and Go has a named return feature itself (which V interestingly did not copy),
## I really attribute this more to Nim's implicit `result`:
## - https://nim-by-example.github.io/variables/result/
## Nim's `result` is great, but I don't like that it's magic.
## So I opted to make you opt-in by naming it explicitly.

# building on what Go/Odin do, a bare `return` updates the bound values
two :: fn() result: int {
	assert!(result == 0)
	result = 2
	return
}
assert!(two() == 2)

random_user :: fn() u: User {
	print(u) # User.{}
	u.name = "I Dunno"
	return
}
ru :: random_user()
assert!(ru.name == "I Dunno")

# this really just skips the step of explicitly initializing a zeroed var
divmod :: fn(a: int, b: int) out: (int, int) {
	out.0 = a / b
	out.1 = a % b
	return
}

# results take the param grammar, so slots group, default, and each named slot is a zeroed local
# a bare `return` yields them all, after defers run
divmod :: fn(a, b: int) (q, r: int) {
	q = a / b
	r = a % b
	return
}
# a one-slot list is the bare value, and a list is all names or all types
count :: fn() (n: int) { n = 3; return } # int, not a 1-tuple

# a trailing `?Error` slot makes the fn fallible, so `defer or` sees it
commit :: fn(db: Db) (tx: Tx, err: ?Error) {
	tx = db.begin()
	defer or tx.abort()
	tx.write(rows) or { err = $; return }
	return
}

# a lone `?T` or `E!T` slot holds the zeroed `T`
evens :: fn(n: int) out: string![]int {
	if n < 0 { return error("negative") }
	loop i in ..n { out << i * 2 }
	return
}
# and a bare `return` yields `none` until something writes `out`
find :: fn(xs: []int) out: ?int {
	loop x in xs { if x > 3 { out = x; break } }
	return
}
assert! find([1]) == none

# default values
three :: fn() r := 2 {
	r = 3
	return
}

# trailing params can default too, evaluated at the callsite
# a default may reference any earlier param, including `self`
wrap :: fn(s: string, left: string, right: string = left) string { left + s + right }
assert!(wrap("hi", "|") == "|hi|")

# `:=` takes the type from the default
step :: fn(x: int, by := 1) int { x + by }
assert! step(1) == 2

# named arguments

# an argument may be named, to reorder or to skip over a default
win :: fn(title: string, x := 0, y := 0, w := 854, h := 480) string { "{title} {w}x{h}" }
assert! win("hi", h = 360) == "hi 854x360"

# varargs

sum :: fn(xs: ..int) int { xs.fold(0, +) }
print :: fn(args: ..any)

between :: fn(open: string, items: ..string, close: string) string
between("[", "a", "b", "c", "]") # ["a", "b", "c"]
between("[", "]") # []
join :: fn(parts: ..string, sep := ",") # defaults after varargs are named-only
join("a", "b", sep = "/")

log(:info, ..parts) # a slice spreads into the vararg slot, no copy
log(:info, "pre", ..parts, "post")
sum(..4) # an int spreads its span, sum(0, 1, 2, 3)

## pure functions

# `@pure` is a compiler-verified contract for deterministic functions with no side effects
# a @pure fn may not perform IO, touch globals or module-level state, or call non-pure fns

@pure square :: fn(x: int) int do x * x

# @pure fns may call other @pure fns
@pure
sum_of_squares :: fn(a: int, b: int) int {
	add(square(a), square(b))
}

# anon @pure
# useful when passing to a higher-order fn that requires a purity guarantee
# (or for theoretically possible optimization from the theoretical compiler)
result :: data.map(@pure fn (x: int) int { x * x })

## leading literals

# if there's only one literal arg, the parens may be dropped
foo "bar"
print "lol"
sleep 1_000
log.group :process
print point.x + 1
print Point.{ x = 1, y = 2 }
print -2

# it runs to end of statement, so it is a statement form, like a parenless macro call.
# inside brackets a comma-less list wins: `(lat long 4)` is a 3-tuple

# this can be used in conjunction with trailing functions
benchmark 1_000_000 { do_work() }
config :production { ... }
hook .startup { ... }
# the block attaches to the nearest call before it, so `print xs.filter { $ > 2 }` filters, then prints

## structs

Point :: struct {
	x: int
	y: int
}

point :: Point.{
	x = 19
	y = 90
}

# one line
point :: Point.{ x = 19, y = 88 }

# zero values when unspecified
origin :: Point.{}
# `T.{}` is the zero value of any type that has one
assert! ?Point.{} == none
assert! int.{} == 0

# support default field values
User :: struct {
	age: int
	name: string
	swag: int = 5
}

# pointers

# `^T` is a pointer to a `T` value
# `&x` takes the address of a value (only works on mutable bindings)
x := 5
p := &x

# `p^` reads/writes through a pointer
p^ = 6
assert!(x == 6)

# `&` boxes a temporary, which is an explicit heap allocation
u: ^User = &User.{} # the type is inferable, I just have it here for clarity
v := u # same user, not a copy
v.swag = 9 # `.` auto derefs
assert!(u.swag == 9)
# writing through a pointer requires a `mut` binding

# `^T` currently has no zero value (I'm debating adding `nil` to Oi), but `?^T` is mostly the same thing
next: ?^User = none

# required fields
Foo :: struct {
	n: int @required
}

# short struct literals
normal :: Point.{
	x = 2
	y = 1
}
short :: Point.{3, 2}

# a positional prefix can stop early, leaving the rest zeroed
partial :: Point.{3}

# the type name can be dropped when it's known from context (typed decl, call arg, return, field value)
p : Point = .{ x = 2, y = 1 }
o : ?Point = .{ x = 2 }

# positional values go before named fields, like call args
q :: Point.{ 3, y = 1 }

# tuple structs

# a struct can take a tuple body instead of a record body
Money :: struct (int)
Point :: struct (x: float, y: float)
m :: Money.(500)
p :: Point.(1.0, 2.0)
p :: Point.{ x = 1.0, y = 2.0 } # named fields work too
assert!(p.0 == p.x)
print(m.0) # 500

# these types are distinct, unlike type aliases
pay :: fn(m: Money) {}
# pay(500) # error: expected Money, got int
pay(Money.(500))

# can receive methods
Money :< {
	str :: fn(self) string {
		"${self.0}"
	}
	# inside its own methods, operators pass through to the field
	double :: fn(self) Self {
		self * 2
	}
}
print(Money.(5)) # $5
print(Money.(5).double()) # $10

# tuple structs are nominal step-bros of type aliases
# transparent types
Money :: float
UserId :: int | string
Pair[T] :: (T, T)
# distinct types
Money :: struct (float)
UserId :: struct (int | string)

# struct update

User :: struct {
	name: string
	age: int
	is_registered: bool
}

register :: fn(u: User) User {
	return User.{
		..u
		is_registered = true
	}
}

user := User.{
	name = "abc"
	age = 23
}
user = register(user)

# trailing records

Options :: struct {
	foo: int
	bar: bool
}
User :< {
	with_options :: fn(self; opt: Options) {
		print(opt)
	}
}
user :: User.{}
user.with_options(bar = true, foo = 4)
# same record literal as `Options.{ bar = true, foo = 4 }`, just braceless, coerced against the last param's struct type

# annotating with `@params` lets a trailing record be omitted
# otherwise you need to specify at least one field or the compiler will error
# (@params means the empty literal `.{}` is allowed too)
@params
Settings :: struct {
	idk: int
}
User :< {
	with_settings :: fn(self; settings: Settings) {
		print(settings)
	}
}
user.with_settings()

# visibility

User :: struct {
	# fields are private by default
	name: string
	# `pub` modifier can alter the visibility
	pub email: string
}

# anonymous structs

Food :: struct {
	name: string
	nutrition: struct {
		calories: int
	}
}

# the dot literal coerces to the field's type
apple := Food.{
	name = "apple"
	nutrition = .{
		calories = 4
	}
}

# short struct literals work too, named or positional
pear := Food.{
	name = "pear"
	nutrition = .{ 5 }
}

# with nothing expected, a fully named literal infers an anonymous struct
pos := .{ x = 1, y = 2 }

# anonymous structs are usable in any type signature
open :: fn(opts: struct { retries: int }) struct { ok: bool } {
	.{ ok = opts.retries > 0 }
}

# static struct methods
User :< {
	new :: fn() Self {
		Self.{}
	}
}
user :: User.new()

# struct methods
User :< {
	can_register :: fn(self) bool {
		self.age > 16
	}
	# calling a `mut self` method requires the receiver to be a `mut` binding
	set_age :: fn(mut self; age: int) {
		self.age = age
	}
}

# any module may amend any type
use shapes
shapes.P :< { pub dbl :: fn(self) int { self.x * 2 } }
string :< { pub shout :: fn(self) string { self + "!" } }

# embedded structs

Profile :: struct {
	Options
	name: string
}

profile :: Profile.{
	foo = 4
	name = "one cool dude"
}
assert! profile.foo == profile.Options.foo

# you can refer to and assign to embedded structs directly
profile := Profile.{
	Options = Options.{
		foo = 200
	}
}
print(profile.Options)
profile.Options = Options.{}

# operator overloading

# can override by claiming built-in traits, like `Add`, `Sub`, `Mul`, `Div`, `Mod`

Point :: struct {
	x: int
	y: int
}

Point :< {
	zero :: fn() Self { Point.{0, 0} }
}

Point : Add < {
	add :: fn(self, other: Self) Self {
		Self.{ self.x + other.x, self.y + other.y }
	}
}
assert!(Point.{1, 0} + Point.{2, 3} == Point.{3, 3})

# `==` and `!=` compare values
assert!((1, "a") == (1, "a"))

# claim `Eq` to define equality yourself
Frac :: struct { num: int, den: int }
Frac : Eq < {
	eq :: fn(self, other: Self) bool {
		self.num * other.den == other.num * self.den
	}
}
assert!(Frac.{1, 2} == Frac.{2, 4})

# unary `-` dispatches to a `Neg` claim
Point : Neg < {
	neg :: fn(self) Self { Self.{ -self.x, -self.y } }
}
assert! -Point.{1, 2} == Point.{-1, -2}

# unary fns get the arithmetic traits pointwise, with a scalar allowed on the right
sq :: fn(x: int) int { x * x }
dbl :: fn(x: int) int { x * 2 }
assert! (sq + dbl)(3) == 15 && (sq * 2)(3) == 18 && (-sq)(3) == -9

# `< > <= >=` all derive from `PartialCmp`, where `none` means incomparable and makes each false
# a total order claims `Cmp`, whose defaults fill `PartialCmp` and `Eq` too
Frac : Cmp < {
	cmp :: fn(self, other: Self) Ordering {
		lhs :: self.num * other.den
		rhs :: other.num * self.den
		if lhs < rhs { .less } else if lhs > rhs { .greater } else { .equal }
	}
}
assert!(Frac.{1, 3} < Frac.{1, 2})

# comparisons chain, so `a < b <= c` is `a < b && b <= c` with `b` evaluated once
assert!(Frac.{1, 3} < Frac.{1, 2} <= Frac.{2, 4})

# `in` dispatches to a `Contains[T]` claim, so any type can be searched
Bag :: struct { items: []int }
Bag : Contains[int] < {
	contains :: fn(self; v: int) bool { v in self.items }
}
assert!(2 in Bag.{ items = [1 2 3] })

# `ord` dispatches to an `Ordinal` claim
Dir :: struct { deg: int }
Dir : Ordinal < {
	count :: 4
	index :: fn(self) int { self.deg / 90 }
	from_index :: fn(i: int) ?Dir {
		if i >= 0 && i < 4 { Dir.{ i * 90 } } else { none }
	}
	ord :: fn(self) int do self.deg
}
assert! ord(Dir.{180}) == 180

# `x[i]` and `x[i] = v` dispatch to `Index[I, T]` and `IndexAssign[I, T]` claims
Bag : Index[int, int] < {
	index :: fn(self; i: int) int { self.items[i] }
}
assert!(Bag.{ items = [1 2 3] }[1] == 2)

# enums can claim operator traits too
Dir :: enum { up, down }
Dir : PartialCmp < {
	partial_cmp :: fn(self, other: Self) ?Ordering {
		if self == other { .equal } else if self == .down { .less } else { .greater }
	}
}
assert!(Dir.down < Dir.up)

# arithmetic fills don't need to be of the same type
Scale :: struct { f: int }
Scale : Mul < {
	mul :: fn(self; other: int) Self { Self.{ self.f * other } }
}
assert!(Scale.{3} * 2 == 2 * Scale.{3}) # + and * are commutative

## traits

# a trait is a set of behaviors and/or data
Animal :: trait {
	# field requirement
	kind: string

	# method requirement
	speak: fn(self) string

	# default methods build on the requirements
	# may be overridden
	shout :: fn(self) string {
		self.speak().upper()
	}
}

Dog :: struct { kind: string }
Cat :: struct { kind: string }
Person :: struct {
	kind := "Human"
}

# traits are satisfied by an explicit implementation
Dog : Animal < {
	speak :: fn(self) string { "woof" }
}
Cat : Animal < {
	speak :: fn(self) string { "meow" }
}
Person : Animal < {
	speak :: fn(self) string { "Lorem ipsum..." }
}

# an embedded struct can satisfy requirements too
Meta :: struct { kind: string, id: int }
Enemy :: struct {
	Meta
	hp: int
}
Enemy : Animal < { speak :: fn(self) string { "rawr" } }

demo_traits :: fn() {
	dog :: Dog.{"Collie"}
	cat :: Cat.{"Egyptian Mau"}
	animals :: Animal.[dog, cat]

	loop animal in animals {
		print "a {animal.kind} says: {animal.speak()}"
	}
}

# use `is` to check whether a type satisfies a trait
assert!(Person is Animal)

# traits can use `@implicit` to opt-in to structural / duck typing
# any type with the right shape satisfies it even without an implementation block
@implicit
Fruit :: trait {
	seeds: bool
	color: Color
}
Kiwi :: struct {
	seeds := true
	color: Color = :green
}
Apple :: struct {
	seeds := true
	color: Color = :red
}
Bike :: struct {
	color: Color = :purple
}
# a bare claim needs no body when the shape is already satisfied
Apple :< Fruit
assert!(Kiwi is Fruit)
assert!(Apple is Fruit)
assert!(Bike !is Fruit)

# every type is `Display`, rendered by its `fmt` or `str`, or derived
Kiwi :< { str :: fn(self) string { "kiwi" } }
Apple :< { fmt :: fn(self; mut w: Write) { w.write("apple") } }

# and `Debug`, through its `debug`, or derived
Kiwi :< { debug :: fn(self; mut w: Write) { w.write("Kiwi!") } }
assert!("hi".repr() == "\"hi\"")

## static vs dynamic dispatch

# A trait used as a bound is static: monomorphized per concrete type.
# no vtable, no indirection, no allocation
greet[A: Animal] :: fn(a: A) { print(a.shout()) }

# A trait used directly as a type is dynamic: a trait object behind a vtable.
zoo := Animal.[Dog.{"collie"}, Cat.{"mau"}, Enemy.{ kind = "boss", hp = 9 }]
loop a in zoo { print "a {a.kind} says {a.speak()}" }

## associated types

# an associated type is just a slot whose type is `type`, filled per claim
Iterator :: trait {
	Item: type
	next: fn(mut self) ?Item
}
ArrayIter[T] :: struct { items: []T, at: int }
ArrayIter[T] : Iterator < {
	Item :: T
	next :: fn(mut self) ?T {
		if self.at == self.items.len() { return none }
		defer self.at += 1
		self.items[self.at]
	}
}

## supertraits

# require another trait alongside this one
# every Cmp is also a PartialCmp and an Eq
Cmp : PartialCmp, Eq : trait {
	cmp: fn(self, other: Self) Ordering
	partial_cmp :: fn(self, other: Self) ?Ordering do self.cmp(other)
	eq :: fn(self, other: Self) bool do self.cmp(other) == .equal
}
max[T: Cmp] :: fn(a: T, b: T) T {
	if a.cmp(b) == .greater { a } else { b }
}

# a type param may default, for when nothing at the callsite pins it
parse_int[T :: int] :: fn(s: string) ?T { ... }
n :: parse_int("42")? # T = int
b :: parse_int[u8]("42")? # an explicit arg or an inferred one wins

## associated constants

Bounded :: trait {
	min: Self
	max: Self
}
i8 : Bounded < {
	min :: -128
	max :: 127
}

## conversions

# traits can have type params too
From[T] :: trait { from: fn(v: T) Self }
TryFrom[T] :: trait { try_from: fn(v: T) !Self }

Money :: struct { cents: int }
Money : From[int] < { from :: fn(n: int) Self { Money.{ n } } }
Money : From[string] < { from :: fn(s: string) Self { Money.{ int.try_from(s) or 0 } } }
assert!(Money.from(5).cents == Money.from("5").cents)

## blanket claims

# claim a trait for every type that already meets a bound
Greet :: trait { greet: fn(self) string }
[T: Display] T : Greet < { greet :: fn(self) string { "hi {self}" } }
assert! 5.greet() == "hi 5"
# a concrete `Greet` claim on a `Display` type is a compile error, since the blanket already covers it

## marker traits

# traits don't have to have methods or fields or anything
Copy :: trait {}
Point :< Copy

## delegation

# `via` routes a claim through any field that already satisfies it
Horn :: struct { kind: string }
Horn : Animal < {
	speak :: fn(self) string { "honk" }
}
Car :: struct {
	Horn
}
Car :< Animal via Horn

# a `via` claim may override individual methods, routing the rest through the stated field
Car : Animal via Horn < { speak :: fn(self) string { "HONK HONK" } }
Wagon :: struct { horn: Horn }
Wagon :< Animal via horn

# embedding trait objects promotes their claims
Ctx :: struct {
	Error
	where: string
}
Ctx : Error < { message :: fn(self) string { "{self.where}: {self.Error.message()}" } }

## composite types

#{
	every type constructor composes with every other, to any depth

	| Oi Syntax | Meaning | Rust Equivalent |
	| --- | --- | --- |
	| `[]T` | Dynamic array | `Vec<T>` |
	| `[N]T` | Fixed array | `[T; N]` |
	| `[K]V` | Map | `HashMap<K, V>` |
	| `(A, B)` | Tuple | `(A, B)` |
	| `?T` | Optional | `Option<T>` |
	| `!T` | Result | `Result<T, _>` (error is any `Error`) |
	| `E!T` | Result | `Result<T, E>` (error pinned to `E`) |
	| `^T` | Pointer | `Rc<T>` |
	| `fn (A) R` | Function | `fn(A) -> R` |
	| `..T` | Vararg, param position only, body sees `[]T` | - |
	| `Foo[T]` | Generic instance | `Foo<T>` |
	| `Trait` | Trait object | `&dyn Trait` |

	the prefix shorthands (`[]` `[N]` `[K]` `?` `!` `^`) read left-to-right
	everything else nests in brackets
}#

# nests to any depth
Parsed :: Result[[]?Token, ParseError]

# order matters. these are different types
# `?[]int` -> `Option[[]int]` -> the whole list may be absent
# `[]?int` -> `[]Option[int]` -> each slot may be absent

World :: struct {
	entities: []Entity
	sessions: [UserId][]Session
	cache: [string]?[]u8
	handlers: []fn (Request) !Response
	grid: [16][16]Tile
}

# ?T and !T are shorthands
# `?T` -> `Option[T]`
# `!T` -> `Result[T, Error]`
# `E!T` -> `Result[T, E]`
# the long form and `E!T` pin the error to a specific type
count :: fn(src: string) Result[int, ParseError] { ... } # error pinned
slurp :: fn(path: string) ![]u8 { ... } # error left open
parse :: fn(src: string) ParseError!Ast { ... } # shorthand pin

# generics may nest
Grid[T] :: [][]T
Lookup[V] :: [string]?V

# in expression position a bracket is an index, unless a literal or call follows
grid[x][y] = 0
boxed :: Box[int].{ v = 7 }

# the sandwich middle also names the type when there's nothing to infer from
empty : Stack[int] = Stack.{}
meters : Tagged[Meters] = Tagged.{ value = 5.0 }

## main entrypoint

main :: fn() {
	## variables

	# assignment

	# declaration without assignment
	foo: int # 0
	bar: string # ""
	p: Point # Point.{}
	grid: [3]string # ["", "", ""]

	# declaration with assignment
	a: int = 2
	b: string = "hi"
	c: Car = Car.{}
	m: [int]string = []

	# inferred
	no_mute :: "immutable"
	mute := "mutable"
	mute = "trololololol"

	# multiple assignment
	(foo, bar) :: ("food", "bard")
	(lat long) :: get_coords()

	# swap
	(baz, qux) := ("bazd", "quxd")
	(baz qux) = (qux baz)

	# destructuring

	(q r) := (7 / 2, 7 % 2)
	[first second] :: [1 2 3]
	Point.{ x, y } :: Point.{ 1, 2 }
	Point.{ y = b, x } := Point.{ 1, 2 }

	# spans accepted
	[head, ..tail] :: [1 2 3]
	[first, .., last] :: [1 2 3]
	(one, ..) :: (1, "two", 3.0)

	# `_` skips
	(one, _) :: (1, 2)

	## primitives

	bull :: true
	str :: "string"
	integer :: 1337
	flt :: 69.420

	# spans

	# half-open by default, `..=` makes it inclusive
	between := 1..3 # 1, 2
	inclusive := 1..=3 # 1, 2, 3
	after := 1..
	# prefix `..x` is the values below x, from its type's zero. a list or the vararg slot receives them spread
	until := ..3 # 0..3
	upto_z := ..='z'
	assert! [..3] == [0 1 2]
	# bare `..` is as much as the receiver can take
	all := .. # 0..
	bytes: Span[u8] = .. # 0..=255
	assert! [4]int.[7, .., 9] == [7 1 2 9]

	# names take one element each, the first of a longer span. a shorter one is an error
	a, b, c := .. # 0, 1, 2
	lo, hi := 5.. # 5, 6

	# `..T` spreads an int, rune or enum type, every value it has
	assert! [..u8].len() == 256

	# a wider int fits in it or clamps to it, and stays an int
	big := 300
	assert! big !in ..u8 && big.clamp(..u8) == 255

	# `..x..` splits at x, the pair `..x, x..`
	left, right := [10 20 30 40 50][..2..] # [10 20], [30 40 50]
	assert! ([10 20][..5..] or ([], [])) == ([], [])
	assert! u8.(200) in 100..250
	crossing_over_with_john_edward := -4..4

	# first, second, last: step and its sign are inferred
	evens := 0..2..=10
	countdown := 10..9..0

	# every form steps, a prefix takes the whole span to its right
	assert! (..2)..10 == 0..2..10

	# `..` binds tighter than every binary operator but `**`, and a span is a value with operators
	assert! 2..4 + 3 == 5..7
	assert! 0..5 * 2 == 0..2..10
	# `|` `&` `~` `-` are set ops, `|` `-` `~` yield a `Spans` and `&` stays a span
	assert! 0..10 & 5..20 == 5..10
	assert! 1..3 | 3..5 == 1..5
	assert! 0..3 | 7..9 <= 0..10
	gaps := -4..4 - -2..2 # -4..-2 | 2..4
	# a span casts to an array or a set
	assert! []int.(2..=4) == [2 3 4]
	assert! [int]().(2..4) == .[2 3]
	# a span is a value, and `.iter()` is its lazy cursor
	assert! (3..).iter().map { $ * $ }.take(2).collect() == [9 16]

	# paths
	# `fs.Path` is `/`-separated, and any string arg converts through its `From[string]`
	# `p"..."` resolves against the dir of the file it's written in, at compile time
	hero := fs.read_bytes(p"art/hero.png")
	conf : fs.Path : p"conf"
	cfg :: conf / "app.toml"
	cfg.parent() == conf
	cfg.name() == "app.toml"
	cfg.ext() == "toml"

	# numbers

	# number literals are `int` (`i64`) and `float` (`f64`) unless otherwise indicated
	i := 55 # int AKA i64
	f := 55.55 # float AKA f64
	e_notation_float := 10e2 # 1000.0

	# can use a prefix to denote common notations
	# these are all 123
	a0 := 123
	a1 := 0x7B
	a2 := 0b01111011
	a3 := 0o173

	# can separate arbitrarily with `_`
	bil := 1_000_000_000
	wtf := 1_2_3_4_5
	floater := 10_000.22
	binary_mask := 0b1_1111_1111
	permissions := 0o7_5_5
	big_addr := 0xFF80_0000_0000_0000

	# cast with `T.(value)`, which works for any type
	big_int := i64.(50_000)
	home := cstr."HOME"
	small_unsigned_int := u8.(16)
	Point.(p); Money.(500); ?int.(42)

	# narrowing truncates
	assert!(u8.(300) == 44 && int.(2.9) == 2)

	# ints can be automatically promoted to f64 or larger-width ints
	assert!(2 + 1.0 == 3.0)
	# an integral float literal also fits an int type, `x: int = 1.0`, but `1.5` is an error

	# supports arbitrary bit-width integers, like Zig
	# use `i<width>` and `u<width>`, where width in [1, 65535]
	weird_one := i2.(1)
	wat := u7.(1000)

	# supported floating types are: f16 f32 f64 f80 f128

	# sized bools b8 b16 b32 b64 act like `bool` but are stored in that many bits, for C layouts
	vsync := b32.(true)
	assert! bool.(vsync) && !!vsync

	# strings

	normal := "NORMAL mode"
	raw := r"there is no\nescape"
	regex := r"\d+\.\d+"
	multiline := "
		strings are multiline
	"
	assert! multiline == "\n\t\tstrings are multiline\n\t"

	# escape characters
	# \n \t \r \0 \\ \" \e \a \b \f \v, \xNN (2 hex digits, ASCII) and \u{H..}
	assert! "\x41\u{1F600}" == "A😀"

	# `"""` needs no `"` escaping, takes the same prefixes, and closes at the first unescaped `"""`
	quoted := """he said "hi" and left"""
	quoted_raw := r"""a \d+ "regex" pattern"""

	# a `"""` body starting on its own line dedents to its shallowest line, losing its opening and closing lines
	block := """
		indentation is stripped
			but deeper lines keep their depth
		"""
	assert! block == "indentation is stripped\n\tbut deeper lines keep their depth"
	indented := """
		kept
	"""
	assert! indented == "\tkept"

	# any run of three or more quotes opens one, so a body can hold a shorter run
	holds_a_run := """"a """ inside""""
	trailing := """ends in a quote: \""""

	# strings are immutable bytes behind a pointer+length handle
	# (the buffer keeps a trailing NUL outside `len`, so it passes to C as-is)
	assert!("hello".len() == 5)

	# `.cstr()` converts to `cstr`, a NUL-terminated pointer for C boundaries
	# `.str()` copies back the other way
	assert!("hello".cstr().str() == "hello")

	# a string literal passes where `cstr` is expected, zero-cost (already NUL-terminated)

	# indexing is by byte and bounds-checked, like arrays
	assert!("abc"[1] == 98)
	assert!("abc".1 == 98)
	assert!(("abc"[9] or 0) == 0) # a miss panics unless control flow sees the `?u8`

	# range indexing gives a view into the same buffer, no copy
	assert!("hello"[1..3] == "el")
	assert!("hello"[2..] == "llo")

	# concatenation
	assert! "foo" + "bar" == "foobar"

	# ordering is by byte
	assert! "B" < "a" < "ab"

	# searching and cutting around a match
	assert! "k=v=w".find("=") == 1
	assert! "k=v=w".cut("=") == ("k", "v=w")
	assert! "v1.2".cut_prefix("v") == "1.2" && "a.oi".cut_suffix(".oi") == "a"

	# string interpolation
	who := "mom"
	print("hi {who}!")

	# any expression works inside braces
	user := User.{ name = "alice", age = 30 }
	print("{user.name} is {user.age}")
	print("sum: {2 + 2}")
	print("upper: {who.upper()}")

	# escape braces by doubling
	print("use {{braces}} like this")

	# works in multiline strings
	msg := """
		dear {who},
		your balance is {amount}.
		"""
	# but no interpolation in raw strings
	path := r"C:\Users\{who}" # {who} is not interpolated

	# runes

	# `'c'` is one Unicode codepoint, taking the same escapes strings do
	snowman : rune : '\u{2603}'
	quote : rune : '\''

	# strings are bytes, so decoding is explicit
	assert!(snowman.str() == "\u{2603}")
	assert!(snowman.bytes() == [u8.(0xe2), u8.(0x98), u8.(0x83)])
	assert!("h\u{2603}i".runes().len() == 3)
	assert!(string.("h\u{2603}i".runes()) == "h\u{2603}i")
	assert!("h\u{2603}i".at(1) == snowman) # the rune starting at a byte offset

	# offsetting a rune gives a rune, the distance between two is an int
	assert!('a' + 2 == 'c')
	assert!('7' - '0' == 7)

	# `+` with a string or another rune concatenates, `*` repeats
	assert!("h" + snowman + 'i' == "h\u{2603}i")
	assert!('o' + 'i' == "oi")
	assert!('-' * 3 == "---")

	# iterating a string walks its codepoints. index it to walk the bytes.
	value :: "h\u{2603}i"
	loop r in value { print(r) } # h ☃ i
	loop i in 0..value.len() { print(value[i]) } # 104 226 152 131 105

	# arrays

	# collection of 0-indexed elements of the same type
	names := ["john", "jacob", "jingleheimerschmidt"]
	print(names)
	# can be accessed with an index expression
	assert!(names[1] == "jacob")
	i := 1
	assert!(names[i] == names[1])
	# number literals may also be used with dot notation
	assert!(names.0 == "john")
	assert!(names.2 == "jingleheimerschmidt")

	# append with `<<`
	odd := [1, 3, 5]
	odd << 7
	assert!(odd.3 == 7)
	# entire arrays can be appended too
	odd << [9 11]
	assert!(odd.5 == 11)
	assert!(odd.len() == 6)

	# arrays support dropping the commas when only literals are present
	even := [2 4 6]

	# `..` spreads an array into a literal
	all := [..odd, ..even]

	# `in` operator returns whether array contains element
	assert!(6 in even)

	# arrays have fields
	# `len` is the number of initialized elements in the array
	assert!(even.len() == 3)

	# array init
	arr: []int
	arr << 3

	# fixed size arrays

	# dot literals are exact values, with static size, copy semantics, no growth, no allocation
	nums := i32.[1 2 3] # [3]i32
	# anonymous `.{}`, `.[]`, and `.()` resolve against the expected type
	stooges: [3]string = .["Larry" "Curly" "Moe"]
	stooges.2 = "Emil Sitka"
	# if you specify too few values the rest are zeroed
	assert! [3]int.[7] == .[7 0 0]

	# `;` is a stronger comma, and can be used to separate rows in multi-dimensional arrays
	identity: [2][2]int = .[1 0; 0 1]

	# make array with designated initializers
	codes := string.[0 = "ok", 5 = "err"] # [6]string
	# a range key fills every index it covers
	animals := string.[0 = "raven", 1 = "zebra", 3..=5 = "frog", 6..8 = "cat"] # [8]string
	assert! animals.7 == "cat"
	# an omitted start is 0, and an open end runs to the size
	grid: [5]int = .[..2 = 1, 2.. = 7] # [1 1 7 7 7]

	# a fixed array coerces (and makes copy) to `[]T` where one is expected
	roster: []string = stooges

	# maps

	# `key = value` entries make a bracket literal a map
	# keys are literals or variables
	by_id := [1 = "one", 2 = "two"] # [int]string
	by_status := [:ok = 200, :not_found = 404]
	k :: "one"
	num_map := [k = 1, "two" = 2]
	print(num_map["one"])
	typed_map: [string]int
	typed_map["three"] = 4
	typed_map.delete["three"]

	# a missing key reads as zero, and control flow things see the `?V`
	print(num_map["six"], num_map["six"] or 6) # 0 6

	# empty `[]` resolves against the expected collection type
	empty: [string]int = []

	# a key-only `[K]()` is a Set
	tiny: [bool]() = .[true false]
	# a span element fills its keys
	small: [int]() = .[1..3, 7..9] # {1 2 7 8}

	# array slices are subsets of another array
	# used in place a slice is a free view. stored, it is an independent COW value
	# proper array
	even := [0 2 4 6 8]
	# slices of it
	assert! even[1..3] == [2 4]
	assert! even[..3] == [0 2 4]
	assert! even[1..] == [2 4 6 8]
	# a negative range bound counts from the end
	assert! even[-2..] == [6 8]
	# but negative indices like `even[-1]` are errors

	# a span subscript copies in an array of its length, or fills with one value
	marks := [0 0 0 0 0]
	marks[3..] = [7 9] # [0 0 0 7 9]
	marks[..-2] = 1 # [1 1 1 7 9]

	# `op=` on slices is per element or pairwise
	marks[..] += 1 # [2 2 2 8 10]
	marks[..2] *= [3 4] # [6 8 2 8 10]

	# `sort` is in place and stable, `sorted` returns a copy
	assert! even.sorted(>) == [8 6 4 2 0]
	users.sort_by(.name)
	users.sort_by(.age, >)

	# tuples

	# tuples are very important in Oi
	# under the hood many things are tuples, and some if it bleeds through in [hopefully] interesting ways
	# function input params are [planned to be] treated as tuples in the compiler

	# the `$` var you've seen in other places makes this really clear
	its_all_tuples_man :: fn(a: bool, b: int, c: string) (bool, int, string) {
		$
	}
	result := its_all_tuples_man(true, 2, "lol")
	print(result) # (true, 2, "lol")

	# tuples support dropping the commas when only literals are present
	only_nums := (2 3 4)
	other_literals := ("lisp, innit?" true [2 4 5])

	# a tuple type casts like any other, and `.()` infers it from the expected type
	row := (int, string, float).(2 "ciea" 2) # (2, "ciea", 2.0)
	pair : (int, string) = .(1, "a")

	# named tuple fields

	## Naturally every tuple field has a positional index.
	## But they can also optionally be given names.
	## This should remind the reader of tables in Lua (and Revo <3).

	t := (a = 1, b = 2)
	print(t) # (a = 1, b = 2)
	assert!(t.a == t.0)
	assert!(t.b == t.1)

	#{
		These names are purely aliases / hints, and do _not_ affect identity or comparison.
		Think of it like somebody asks us if their rock is the same as our rock.
		We can tell that they are the same, we just happen to know a lot more details about our rock than theirs.
		I've never been great with analogies.
		Anyway don't abuse this. The field names are for convenience, not as a replacement for structs.
	}#
	assert!((x = 4, y = 2) == (4, 2))
	assert!((x = 4, y = 2) == (4, z = 2))

	# names do not need to be given to all indices
	t := (1, b = 2)
	print(t) # (1, b = 2)
	assert!(t.b == t.1)

	# can be used in function return signatures
	split :: fn(value: string) (left: string, right: string) {
		split_once(value, "|") # returns a 2-tuple (a twople? anyone?)
	}
	splat := split("hi|mom")
	l, r := split("hi|mom")
	assert!(splat.left == "hi")
	assert!(splat.right == "mom")
	assert!(splat == (l, r))

	# another example with a common divmod method
	divmod :: fn(a, b: int) (q, r: int) {
		a / b, a % b
	}
	result := divmod(10, 3)
	print(result) # (q = 3, r = 1)
	assert! result == (3, 1)
	assert! result.0 == 3
	assert! result.1 == 1
	assert! result.q == 3
	assert! result.r == 1

	# a tuple spreads into fixed slots, arity statically checked
	show(..divmod(10, 3))
	forward :: fn(a: int, b: int) string { show(..$) }

	# one name keeps the tuple, several destructure it
	q, r := divmod(10, 3)
	both := divmod(10, 3)
	assert! q == both.0 && r == both.1

	http_get :: fn(url: string) (status: int, body: string, headers: []Header) {
		200, "the body", []
	}
	result := http_get("/health")
	print(result) # (status = 200, body = "the body", headers = [])
	assert!(result.body == result.1)

	## unit type

	# (), a 0ple, is the unit type
	# when you have a fn with no return type expressed, it returns `()`
	assert!(() == ())

	# these are all equivalent:
	nada :: fn() {}
	zilch :: fn() () {}
	nope :: fn() {
		()
	}
	no_way :: fn() {
		return ()
	}
	nuh_uh :: fn() {
		return
	}
	assert!(nada() == zilch())
	assert!(nada() == nope())
	assert!(nada() == no_way())
	assert!(nada() == nuh_uh())
	assert!(nada() == ())

	## never

	# `never` indicates that a fn should not return
	foo :: fn() never {
		loop {}
	}
	foo()
	unreachable!("the above fn should never have finished")

	## atoms

	# Oi has first-class atoms
	:foo
	assert!(:foo != :bar)
	food := :apple
	assert!(food == :apple)

	# atoms coerce to enum variants when the type is known from context
	# NOTE: atoms by definition cannot carry payloads
	Color :: enum { red blue }
	c := Color.red # fully qualified
	c = .red # type inferred from declaration
	c = :blue # type inferred from declaration and coerced
	assert!(c == Color.blue)
	assert!(Color.blue == :blue)

	Stat :: enum { health mana stamina }
	User :: struct {
		stat: Stat
	}
	user1 := User.{ stat = .mana }
	user2 := User.{ stat = :mana }
	assert!(user1.stat == user2.stat)

	# this might be useful for quick prototyping?
	# nothing at the callsites needs to change when you later add the definition
	# NOTE: TBH I might remove this feature or make it a compiler warning when a typed enum exists.

	# prototype code
	state := :loading
	state = :ready

	# on a later pass, adding the enum turns on strong typing and compiler checks
	# STYLE: if an enum exists, prefer `.foo`
	State :: enum { loading ready error }

	# atoms work in type position
	status :: fn() :ok { :ok }

	# `atom` is the open type
	tag :: fn() atom { :ok }
	label :: fn(a: atom) string { "got {a}" }
	tags : [atom]int : [:a = 1, :b = 2]

	## operators

	# precedence, tightest first. every infix operator is left-associative except `**`
	#   .  []  ()  ?  ^
	#   @  -  !  **  **|
	#   ..  ..=
	#   *  /  %  %%  *|  *%
	#   +  -  +|  -|  +%  -%
	#   <<  >>  <<|
	#   &
	#   ~
	#   |
	#   <  >  <=  >=  is
	#   ==  !=  in
	#   &&
	#   ||
	#   |>

	# `!` negates applicable infix operators
	assert! true != false
	assert! 3 !in [1, 2]
	assert! string !is Float
	# `!` also negates a predicate, as in `xs.filter(!seen.contains)`

	# `**` is for exponents, and it associates right
	assert! 2 ** 3 ** 2 == 512

	# bitwise: `&` and, `|` or, `~` xor (_not_ `^`), `!` complement
	assert! 0b1100 & 0b1010 == 0b1000
	assert! 0b1100 | 0b1010 == 0b1110
	assert! 0b1100 ~ 0b1010 == 0b0110
	assert! !0 == -1

	# `>>` is arithmetic on signed ints, logical on unsigned
	assert! -8 >> 1 == -4 && u8.(0b1000_0000) >> 1 == 64

	# the shift count wraps at the operand's width
	assert! 1 << 64 == 1

	# `<<` takes its meaning from the left operand. ints shift, arrays append, and sets insert
	# append yields the array, so it chains
	nums := [ 1 ]
	nums << 2 << 3
	assert! nums == [ 1, 2, 3 ]

	# int `+ - * **` and prefix `-` panic on overflow
	# wrrapping ops intentionally wrap instead: +% -% *%
	assert! u8.(255) +% 1 == 0
	assert! int.max +% 1 == int.min
	assert! i8.(64) *% 2 == -128

	# saturating ops clamp to the type's range instead: +| -| *| <<| **|
	assert! u8.(250) +| 10 == 255 && u8.(3) -| 5 == 0
	assert! int.max +| 1 == int.max && 0 -| int.min == int.max
	assert! i8.(1) <<| 7 == 127 && u8.(2) **| 9 == 255

	# every binary operator has an assign form: += -= *= **= /= %= %%= &= |= ~= <<= >>= +|= -|= *|= **|= <<|= +%= -%= *%=
	flags := 0b1100
	flags |= 0b0001
	flags ~= 0b1000
	assert! flags == 0b0101

	READ :: 0b100
	WRITE :: 0b010
	ALL :: READ | WRITE
	assert! ALL == 0b110

	# claim `Not BitAnd BitOr BitXor Shl Shr` to overload these

	# `.=` assigns through the target's own fields and methods
	node .= next # `node = node.next`
	s .= trim() # `s = s.trim()`

	## types

	# type aliases
	Score :: int
	Speed :: (Point, int)

	# function signatures can be aliased
	Operation :: fn (int) int
	op :: fn(n: int, f: Operation) int {
		return f(n)
	}
	double :: fn(n: int) int {
		return 2 * n
	}
	# explicit cast
	print(op(4, Operation.(double))) # 8
	# duck typing
	print(op(4, double)) # 8
	# anonymous function
	print(op(4, fn (n: int) int {
		return 3 * n
	})) # 12
	# anonymous function shorthand (types inferred, input accessible via `$`)
	print(op(4, fn { $ * 4 })) # 16

	# all types have zeroed values
	u := User.{}
	assert!(u.age == 0)
	assert!(u.name == "")

	## control flow

	i := 2
	if i == 0 {
		print("zero")
	} else if i == 1 {
		print("one")
	} else {
		print("idk")
	}

	# a pattern bind in the header is a test (Rust `if let`)
	Coin :: enum { quarter(atom) penny }
	coin :: Coin.quarter.(:wa)
	if .quarter.(state) := coin do print(state) # :wa
	if .penny := coin do print("a penny") else do print("not a penny")

	# as a statement it binds for the rest of the block
	.quarter.(state) := coin or return
	.quarter.(state) := coin and print($) or print("not a quarter")
	# as a value it is the Option of its names
	state := (.quarter.(s) := coin) # ?atom

	# binding a `?T` or `!T` unwraps it
	if v := maybe do print(v)

	# control flow headers share scope with their bodies
	if (n := count()) > 9 do print(n) else do print(n, "is small")
	# `;` sequences clauses, `,` requires every clause in the group to hold
	if { n := count(); n > 9 } do print(n)
	if n := count(); n > 9 do print(n)
	if .some.(a) := f(), a > 2 do print(a)

	# `do` takes a single statement instead of a block, anywhere a block is expected
	if i == 2 do print("two")
	if i > 0 do print("positive") else do print("nope")
	loop i < 9 do i += 1
	loop n in 0..3 do print(n)
	triple :: fn(n: int) int do n * 3

	## matching

	# arms are `pattern => expr,` (last comma optional) or `pattern => { block }`

	# `_` for catch-all
	os := "linux"
	match os {
		"darwin" => print("I used to hate macOS but now I realize it's at least better than Windows."),
		"linux" => print("I use Artix Linux btw"),
		_ => print(os),
	}

	# header binds are in scope for every arm
	match n := count() { 0 => print("none"), _ => print(n) }

	# or an `else` after the braces, like `if`
	match n := count() { 0 => print("none") } else do print(n)
	match c { .red => 1 } else if dim { 2 } else { 3 }

	# can be used as an if-else chain
	# evaluated in order, first match wins if multiple satisfy the condition

	# comma can be used to test multiple values
	is_red_or_blue :: fn(c: Color) bool {
		return match c {
			.red, .blue => true,
			.green => false,
		}
	}

	# arm guards
	match opt {
		.some.(n) if n > 3 => "big",
		.some.(n) => "small",
		.none => "none"
	}

	# a trailing `fallthrough` enters the next arm's body
	match n {
		1 => { print("one"); fallthrough },
		2 => print("two"),
		_ => (),
	}

	# a value pattern tests `==` or `contains`
	match c {
		'0'..='9' => "digit",
		(lower) => "lower",
		_ => "other",
	}

	# comma subjects match as a tuple
	match x, y {
		(0, 0) => "origin",
		(_, 0) => "on the x axis",
		(-9..10, _) => "near",
		_ => "far",
	}
	match opt {
		.some.((0, y)) => y,
		.some.((x, 1..3)) => x,
		_ => -1,
	}

	# fields take sub-patterns
	match u := user {
		User.{ age = 0..18 } => "minor: {u.name}",
		_ => "adult",
	}
	match shape {
		.circle.{ radius = 0.0 } => "tiny circle",
		_ => "",
	}

	# spans let you specify max/min lengths and stuff
	match xs {
		[] => "empty",
		[x] => "just {x}",
		[first, ..rest] => "{first} and {rest.len()} more",
	}

	# `x is P` is a bool, true when arm `P` would match
	# `!is` negates it
	assert! n is 1..9 && (n, 2) is (5, _) && opt is .some.(2)
	assert! user is User.{ age = 0..18 } && n !is 3

	# `|` alternates, at the top or nested in a sub-pattern
	assert! c is .red | .green && k is :x | :y && id is int | string
	assert! opt is .some.(1 | 2) && n is 1..3 | 4..6

	# interpolated strings are patterns
	if "p={x},{y}" := line do print(x, y)
	loop "{name}: {score}" in lines do print(name, score)
	# a typed hole reads its own text if `T : Scan`, and otherwise converts through `TryFrom[string]`
	match line {
		"noop" => tick(),
		"addx {n: int}" => add(n),
		"{dir: Dir}{n: int}" => step(dir, n),
		"move {n} to {(home)}" => print("home by", n),
		"move {n} to {at}" => shift(n, at),
		_ => (),
	}
	assert! "v1.2" is "v{_}" && "1.2" !is "v{_}"

	## loops

	# `loop {}`: infinite
	# `loop <cond> {}`: while
	# `loop <iter> {}`: for
	# `loop <pattern> in <iter> {}`: for with bindings

	# forever
	loop {
		print("are we there yet?")
	}

	# while
	i := 0
	loop i <= 3 {
		print("are we there yet?")
		i += 1
	}

	# a block header shares scope with the body
	loop { n := next(); n > 0 } do print(n)

	# any iterable header runs the body once per item
	loop 0..3 { print("hi") }

	# `loop <expr>` makes the expression the body
	loop if i < 6 { i += 1 } else { break }

	# a body that can fall through ends the loop when it does
	it := (0..3).iter()
	loop match it.next() {
		.some.(n) => print(n),
	}
	# a pattern bind in a loop header runs the body until it stops matching (Rust `while let`)
	rest := (0..3).iter()
	loop .some.(n) := rest.next() do print(n)

	# cover every case and it runs until an arm breaks
	loop match recv(ch) {
		.done => break :done,
		.got.(x) => print("got", x),
	}

	# for
	loop i in 0..5 {
		print(i)
	}

	# foreach
	loop x in [2 4 6 8] {
		print(x)
	}
	loop (x, y) in [(0, 0) (1, 2)] {
		print((y, x))
	}
	loop Point.{ x } in [Point.{ 1, 2 }] {
		print(x)
	}
	loop [a b] in [[1 2] [3 4]] {
		print(a + b)
	}
	loop b in "hi" {
		print(b)
	}

	# a second name is the key
	loop x, i in [2 4 6] { print(i, x) }
	loop v, k in ["one" = 1, "two" = 2] { print("{k}={v}") }
	loop _, k in m { print(k) }
	loop r, i in "h☃i" { print(i, r) } # 0 h, 1 ☃, 4 i

	# the bind takes param modifiers
	loop mut x, i in xs { x += i } # writes land in xs
	loop move f in fs do f.close() # each element owned by the body, fs is consumed

	# a header is `;`-separated groups of `,`-separated clauses
	# `,` steps every clause in the group each round, and the round ends when any clause ends
	loop x in xs, y in ys { print(x, y) } # zip, shortest wins
	loop x in xs, y := q.pop() { } # until pop misses
	loop x in xs, x < limit { } # until the test fails
	# `;` nests. a comprehension over a nest is flat
	grid :: loop y in ..h; x in ..w do (x, y) # [](int, int)
	# `break` leaves the whole header, `continue` advances the innermost group

	# `break` can carry a value out of the loop
	# an infinite loop always breaks to get out, so it yields `T`
	i = 0
	n := loop {
		i += 1
		if i == 3 { break i * 2 }
	}
	assert! n == 6

	# a loop that can finish without breaking yields `?T`
	first_big :: loop x in [ 1 5 20 ] { if x > 9 do break x }
	no_way :: loop x in [ 1 5 9 ] { if x > 9 do break x }
	assert! first_big == ?int.(20)
	assert! first_big or -1 == 20
	assert! no_way == none
	assert! no_way or -1 == -1

	# list comprehensions
	# a loop with no valued `break` collects its body's tail into `[]T`
	# `continue` skips an element, a bare `break` stops collecting
	squares :: loop x in [ 1 2 3 ] do x ** 2
	evens :: loop x in xs { if x % 2 == 1 do continue; x }
	assert! squares == [ 1 4 9 ]

	# `discard` evaluates, drops the value, and yields `()`
	discard loop x in xs { f(x) }

	# an atom labels a block or loop
	# it may be referred to by some control flow statements
	v := :blk {
		if bad do break :blk 0
		compute()
	}
	loop :outer x in xs {
		loop y in ys { if y == x do continue :outer }
	}
	# plain `break` and `continue` skip labeled blocks
	# with no enclosing `:name`, `break :name` breaks with the atom

	# Iterator/Keyed traits
	# a stream advances itself
	Countdown :: struct { n: int }
	Countdown : Iterator[int] < {
		next :: fn(mut self) ?int {
			if self.n <= 0 { return none }
			self.n -= 1
			self.n
		}
	}
	loop x in Countdown.{ n = 3 } { print(x) }

	# a collection is walked by key, which is the cursor
	Ring :: struct { items: []int, start: int }
	Ring : Keyed[int, int] < {
		pairs :: fn(self; after: ?int) ?(int, int) {
			i :: (after or -1) + 1
			if i >= self.items.len() do return none
			(self.items[(self.start + i) % self.items.len()], i)
		}
	}
	loop x, i in Ring.{ [1 2 3], 1 } do print(i, x) # 0 2, 1 3, 2 1
	(x, i), ok := Ring.{ [1 2 3], 1 }.pairs(none)

	## everything is an expression

	# ternary (`if` is an expression)
	foo := if true { "yes" } else { "no" }
	bar := if true do "yes" else do "no"

	# if no else, uses the zero value of the if body's type
	str := if false { "idk" }
	num := if false do 42
	assert! str == ""
	assert! num == 0

	# bindings and assignments yield the place they wrote, read back after the write
	x := 1
	assert! (x = 3) + 1 == 4
	assert! (x : f64 = 3.0) * 2.0 == 6.0
	user := User.{ name = "ann" }
	assert! (user.name = "bob") == "bob"

	# appends and deletes yield the collection
	xs := [1]
	xs << 2 << 3
	assert! (xs == [1 2 3])
	assert! (xs[0] = 9) == 9

	# a destructuring bind yields the whole rhs
	v := ((a, b) := (1, 2))
	assert! v == (1, 2)

	# assignment chains right-to-left
	a = b = 3

	# built-in functions
	result := assert!(check()) |> next

	# match
	(i, foo, bar, u, me) := (0, true, true, 2, [0 2 4])
	n := match {
		i < 3 => "love ya",
		foo == bar => "soul mates",
		u in me => "🥵",
		_ => "no dice",
	}

	## `Option` and `Result` types

	# `?T` holds `some(T)` or `none`
	# `!T` holds `ok(T)` or an `error` (any type implementing the `Error` trait)
	# bare return values are auto-wrapped

	# `Option` and `Result` are plain generic enums in core
	# `?T` / `!T` / `E!T` are sugar for them, but they can also be used directly
	Option.some(5) == ?int.(5)
	Result[int, string].err("nope") == string!int.(error("nope"))

	Repo :: struct {
		users: []User
		cached_name: ?string # zero value is `none`
	}

	Repo :< {
		# !T returns a value or an error
		find_user :: fn(id: int) !User {
			loop user in self.users {
				if user.id == id { return user }
			}
			return error("User {id} not found")
		}

		# ?T returns a value or `none`
		find_user_if_exists :: fn(id: int) ?User {
			loop user in self.users {
				if user.id == id { return user }
			}
			return none
		}
	}

	# ?T and !T must be handled, and `or` unwraps them
	# $ is the Error value (!T) or none (?T)
	user := repo.find_user(7) or {
		print($.message()) # "User 7 not found"
		return
	}

	# or block can yield a fallback value of the same type
	user := repo.find_user(7) or { User.{ name = "guest" } }

	# or a `?T`/`!T` to try next, which lets `or` chain
	cfg := local_config() or global_config() or Config.{}

	# check error type in the or block
	file := fs.open(path) or {
		if $ is fs.NotFoundError { return create_default($.path) }
		panic!($.message())
	}

	# `and` is the dual of `or`
	# it runs on some/ok with `$` as the unwrapped value
	# a none/error passes through untouched
	name := repo.find_user(7) and $.name # !string

	# a bare value is wrapped, a `?U`/`!U` is flattened
	# a different error type passes through by the same rules as `?`
	manager := repo.find_user(7) and repo.find_user($.manager_id) # !User

	# `and` binds tighter than `or`, and a none from the body falls through to it too
	greeting := repo.find_user_if_exists(id) and "hi {$.name}" or "who?"

	# postfix `?` propagates up to the caller: error out of a !T fn, none out of a ?T fn
	load_config :: fn(path: string) !Config {
		raw := fs.read(path)?
		parse(raw)?
	}

	display_name :: fn(id: int) ?string {
		user := repo.find_user_if_exists(id)?
		user.name
	}

	# creating option/result values directly
	nope :: ?int.(none)
	maybe :: ?int.(42)
	ok :: !int.(7)
	broken :: !int.(error("oops"))

	# bare `none`/`error(..)` branches lift into Options/Results
	half := if n % 2 == 0 { n / 2 } else { none } # ?int
	port := match key { "port" => 80 } else { error("unknown {key}") } # !int

	# in return position `?T` and `!T` are packs, `(T, bool)` and `(T, ?Error)`
	# one binding keeps the enum, two split it, and a miss leaves the value zeroed
	user, found := repo.find_user_if_exists(7)
	user, err := repo.find_user(7)

	# a trailing `?Error` slot makes any pack fallible, keeping a partial result beside its error
	read :: fn(buf: []u8) (n: int, err: ?Error)
	n, err := read(buf) # the bytes that landed before EOF
	n := read(buf)? # `?` propagates err and yields n
	# n := read(buf) # error, one binding would hide the error slot

	# operators like casts and map index drop the ok slot, reading zero on a miss. other subscripts panic
	a: any = "five"
	n := int.(a) # 0
	n := int.(a) or -1
	n, ok := int.(a)

	# ?T / !T wrap the whole tuple in multi-return
	checked_divmod :: fn(a: int, b: int) !(int, int) {
		if b == 0 { return error("division by zero") }
		(a / b, a % b)
	}
	(q, r) := checked_divmod(10, 3)?

	# pinned errors

	# the error type can be specified with `E!T`
	# this is shorthand for `Result[T, E]`, which is equivalent
	NetError :: enum { timeout refused }
	fetch :: fn(url: string) NetError!Response {
		# ...
		return .timeout
	}

	# `$` in the `or` block is always the pinned error type
	res := fetch(url) or {
		if $ == NetError.timeout { return retry(url) }
		panic!("refused")
	}

	# sum types may be used for errors, either named type aliases or inline
	load :: fn(url: string) (NetError | ParseError)!Config {
		res := fetch(url)?
		parse(res.body)?
	}
	cfg := load(url) or match $ {
		is ParseError => panic!("bad config at {$.line}"),
		_ => Config.{},
	}

	# the "error" type can be anything
	lookup : fn() Result[int, string]

	# `error()` can be used to disambiguate when ok/err are both the same type
	foo :: fn() int!int {
		if something_went_wrong() { return error(-42) }
		return 42
	}

	# custom error types
	# claim Error, only override what you need

	ParseError :: struct {
		line: int
		col: int
	}
	ParseError : Error < {
		message :: fn(self) string { "parse error at {self.line}:{self.col}" }
	}

	parse :: fn(src: string) !Ast {
		...
		return ParseError.{ line = 4, col = 2 } # auto-cast to Error
	}

	parse(src) or { panic!($.message()) }

	# `.context()` wraps the error with what was being attempted, keeping the original as its `cause()`
	save :: fs.open(path).context("loading save")? # "loading save: no such file"

	# error `message` fn defaults to `self.str()`
	NetError :: enum { timeout refused }
	NetError :< Error
	fetch :: fn(url: string) NetError!Response {
		return :timeout
	}
	fetch(url) or { panic!($.message()) } # "timeout"

	# error chaining via cause()
	WrappedError :: struct {
		Error
		msg: string
		inner: Error
	}
	WrappedError :< {
		message :: fn(self) string { self.msg }
		cause :: fn(self) ?Error { self.inner }
	}

	## enums

	# plain
	Color :: enum {
		red
		green
		blue
	}
	# fully-qualified enum, for when inference can't help
	c := Color.green
	# shorthand enum when the type is known from context
	c = .red

	# variants with payloads
	Shape :: enum {
		circle { radius: f64 }
		rectangle { width: f64, height: f64 }
		triangle(f64, f64, f64)
		point
	}
	s := Shape.circle.{ radius = 5.0 }
	s := .circle.{ radius = 5.0 }
	s := Shape.triangle.(3.0, 4.0, 5.0)
	s := Shape.point

	# pattern matching (exhaustive)
	area := match s {
		.circle.{ radius } => PI * radius * radius,
		.rectangle.{ width, height } => width * height,
		.triangle.(a, b, c) => heron(a, b, c),
		.point => 0.0,
	}

	# a payload variant is also a type, a `Shape` known to be that variant
	area :: fn(c: Shape.circle) f64 { PI * c.radius * c.radius }
	# `is` unwraps to it, and it passes as a plain `Shape` for free
	match s {
		is .circle => area(s),
		_ => 0.0,
	}

	# specified values
	Status :: enum {
		ok = 200
		not_found = 404
		server_error = 500
	}

	# `ord` gives the discriminant, which defaults to declaration position
	assert! ord(Color.blue) == 2
	assert! ord(Status.not_found) == 404
	# fieldless enums are `Ordinal`
	assert! Status.not_found.index() == 1
	assert! Status.from_index(1) == Status.not_found
	assert! Status.count == 3

	# `values()` is every value keyed by index
	assert! Status.values().iter().collect() == [.ok .not_found .server_error]
	loop s, i in Status { print(i, s) } # 0 ok, 1 not_found, 2 server_error

	# enums are int-backed by default
	assert!(int.(Status.ok) == 200)

	# backed enums

	Code : u8 : enum { ok = 200, err = 250 }
	codes: [2]Code # 2 bytes
	assert!(u8.(Code.err) == 250)
	Tile : rune : enum { floor = '.', wall = '#' }

	# a string backing swaps discriminants for raw values
	# raws default to the variant name and must be unique
	Suit : string : enum {
		hearts = "♥"
		spades = "♠"
		clubs
	}
	# the cast gives the raw, `.str()` gives the variant name
	assert!(string.(Suit.spades) == "♠")
	assert!(string.(Suit.clubs) == "clubs")
	assert!(Suit.spades.str() == "spades")
	# discriminants stay positional
	assert!(ord(Suit.spades) == 1)

	# a backed enum cannot have payload variants

	# first value is default
	c: Color # .red
	s: Shape # .circle.{ radius = 0.0 }

	# methods

	Color :< {
		hex :: fn(self) string {
			match self {
				.red => "#ff0000",
				.green => "#00ff00",
				.blue => "#0000ff",
			}
		}

		is_warm :: fn(self) bool {
			self == .red
		}

		# Associated function (no self)
		primary :: fn() Color {
			.red
		}
	}

	# Display is auto-derived, but may be overridden
	Color : Display < {
		str :: fn(self) string {
			match self {
				.red => "🔴",
				.green => "🟢",
				.blue => "🔵",
			}
		}
	}

	c := Color.red
	print(c.hex()) # "#ff0000"
	default := Color.primary()

	# enums can be created from string or integer value and converted into string

	Cycle :: enum {
		one
		two = 2
		three
	}

	# create enum from value
	print(Cycle.from(10) or { Cycle.three })
	print(Cycle.from("two")?)
	print(Cycle.from(:three) or .one)

	# convert an enum value to a string
	print(Cycle.one.str())

	# the newlines are optional
	Fruit :: enum { apple orange grape }

	## sum types

	Id :: int | string
	Json :: :null | bool | f64 | string | []Json | [string]Json

	# member values coerce when the type is known from context
	id: Id = 7
	id = "abc123"
	# on a value, `is` checks the active member or variant
	assert! id is string && Option.some(5) is .some

	# sum types may be used in type signatures
	lookup :: fn(id: Id) User | :missing { :missing }

	# sum types can be given fills
	Id :< {
		pub str :: fn(self) string {
			match self {
				is int => "#{self}",
				is string => self,
			}
		}
	}

	# nested sum aliases splice in place
	Num :: int | f64
	Value :: Num | string # = int | f64 | string

	# matching is exhaustive
	describe :: fn(id: Id) string {
		match id {
			is int => "numeric: {id}",
			is string => "named: {id}",
		}
	}

	# members must be distinct after alias resolution
	# Bad :: int | int # error: duplicate member

	# the zero value is the first member's zero
	blank: Id # 0

	# sum types are interchangeable
	# NOTE: except for containers like []Id and []Handle
	Handle :: string | int
	h: Handle = blank

	# member order is defined by each type, which determines zero values
	new: Id
	fresh: Handle
	assert!(new != fresh)
	assert!(new == 0)
	assert!(fresh == "")

	# atoms make great sum types
	Status :: :ok | :err

	# to make distinct types, wrap sum type in tuple structs
	UserId :: struct (int | string)

	# `any` is the open type
	x: any = 5
	x = "five"
	describe :: fn(v: any) string {
		match v {
			is int => "int {v}",
			is string => "string {v}",
			_ => "something else", # required, `any` is open
		}
	}
	# the zero value holds nothing and only matches `_` or `else`
	nothing: any

	# `type(x)` is the static type of `x`, fixed at comptime
	# `typeid.(x)` is the runtime type of `x`
	a: any = 1
	assert! type(a) == any && typeid.(a) == int
	b: type(a) = "one"

	## errors

	# built-in Error trait
	Error :: trait {
		message :: fn(self) string { self.str() }
		cause :: fn(self) ?Error { none }
	}

	# `!T` means: `T` or some value implementing `Error`
	read_config :: fn() !Config { ... }

	# crash out
	if false {
		assert!(true, "optional message")
		panic!("uh oh...")
	}

	## blocks

	# blocks are groups of expressions
	# the final expression is the block's value
	three := {
		light_the_beacons()
		3
	}

	# `;` joins lines
	long_but_short := { do_thing(); 3 }

	# blocks are eager and run in place
	# they can fully read and mutate the enclosing scope
	{ x }

	## fn literals

	#{
		Oi has only one way to make a function, which is a fn literal.
		`name :: func` is a named function, a fill in a type body is a method.
		The syntax scales from tiny closures to fully typed, explicitly captured functions.
		```
		fn [captures]? (params)? ret? { body }
		```
		- captures: optional capture spec
			- omitted: fn implicitly captures any enclosing locals it references as read-only borrows
			- []: non-capturing. borrows nothing, so it stores, returns, and escapes freely.
				can still call named functions and read module-level consts/types
			- [x]: captures `x` as a read-only borrow, and nothing else
			- [mut x, y]: captures `x` as an exclusive scoped borrow, `y` read-only, and nothing else
			- [move x]: moves `x` into the fn (using `x` after is an error), and nothing else
			- any bracket (empty or populated) turns implicit capture off, and all referenced locals must then be listed explicitly
			- a fn holding any borrowed capture cannot escape the enclosing scope (unless it `move`s)
		- params: optional param spec
		- ret: optional return spec
	}#

	# a `::` binding is visible in its own body
	fac :: fn(n: int) int { if n < 2 { 1 } else { n * fac(n - 1) } }

	# implicit capture
	n := 10
	scale := fn (x: int) int { x * n }

	# non-capturing
	# NOTE: This does not mean pure. See [pure functions](#pure-functions).
	mul := fn [] (x: int, y: int) int { x * y }
	nums.map(fn [] { $ * 2 })

	# explicit read-only capture
	factor := 3
	triple := fn [factor] (x: int) int { x * factor }

	# explicit mutable capture
	counter := 0
	increment :: fn [mut counter] (x: int) int {
		counter += x
		counter
	}

	# move capture
	spawn(fn [move data] { process(data) })

	## trailing functions

	# if a function is the last argument of a call, it may be written after the parens
	retry(3) fn {
		fetch(url)?
	}

	# if no named params are needed, the `fn` may be omitted (`$` is still accessible)
	retry(3) {
		fetch(url)?
	}

	# if the trailing function is the only argument, the parens may be omitted too
	spawn {
		do_work()
	}
	mutex.lock { do_work() }

	# composed with leading literals, function calls may be written like this:
	# retry(3, fn { ... })
	retry 3 {
		fetch(url)?
	}
	timeout(5.sec) {
		slow_call()
	}

	# like with normal functions, `$` is the input passed to the anonymous function
	db.transaction {
		$.insert(user)
		$.insert(order)
	}

	# a fn header may be provided to name the params
	db.transaction fn(tx) {
		tx.insert(user)
		tx.insert(order)
	}

	## blocks where fns are expected

	# a bare block is a function literal against any expected function type
	double : fn(int) int : { $ * 2 }

	# a literal may omit whatever the expected type supplies: param types, return, or the entire header.
	# names in a fn type are purely optional documentation and never bind
	Handler :: fn(Event) Event
	onclick : Handler : fn(ev) { log(ev); ev }

	# all the same function, because of a couple different composable rules
	onclick :: fn(ev: Event) Event { log(ev); ev }
	onclick : fn(ev: Event) Event : { log($); $ }
	onclick : fn(Event) Event : fn(ev) { log(ev); ev }
	onclick : Handler : fn(ev) { log(ev); ev }

	# `= {}` makes a reassignable fn variable
	on_click : fn(Event) = { log($) }

	## misc.

	# defer

	# defer takes an expression
	f := os.create("out.log")?
	defer f.close()

	# blocks are expressions too
	defer {
		print("closing file")
		f.close()
	}

	# the body is a block literal against `fn(Ret)`, so `$` is the return value where applicable
	do_stuff :: fn() bool {
		defer {
			if !$ {
				print("uh oh...")
			}
		}
		if os.env("DEBUG") { return false }
		return true
	}

	# a bare `return` reads a named result after defers run, so a defer can rewrite it
	# an explicit return or a tail value ignores the bind
	count :: fn() n: int {
		defer { n = 456 }
		n = 123
		return
	}
	assert! count() == 456

	# `defer or` only runs if the fn returned an error or none
	# `$` is the error payload
	# dropped silently on any exit that isn't a return
	defer or eprint($)
	defer or {
		log.error($)
	}

	# `defer and` only runs if the fn returned some/ok, with `$` as the value
	defer and log.info("loaded {$.name}")

	# a trailing block scopes it.
	# it runs the block, then the defer, and yields the block
	data := defer f.close() { f.read()? }
	defer cleanup() do work()

	# a named defer can be disarmed with `cancel`
	defer :rollback tx.abort()
	tx.commit()?
	cancel :rollback

	# defers in loops run at the end of each iteration
	loop {
		defer print("here we go again...")
		do_stuff()
	}

	## pipelines

	call_to_action := "let's do this" |> .trim() |> .upper()

	# if any step returns none, the whole chain is none
	"optional-aware" |> .upper()?
	nickname := find_user(id)
		|> get_profile?
		|> get_display_name?
		or "anonymous"

	# any error short circuits
	"result-aware" |> .upper()?
	result := input |> .trim() |> .upper() |> save?

	# each step gets the piped value as `$`
	# a step without `$` is a fn, applied to it: `save`, `.trim()`, `.name`, `string.trim`, `fn {}`
	# the same fns go anywhere a fn is expected
	users.map(.name.len())
	words.map(string.trim)
	# an operator is `{ $.0 + $.1 }`, or `{ -$ }` against one param
	nums.fold(0, +)
	# an operator expression led by `.x` is one fn, only that `.x` reads `$`
	files.filter(.size > 10)
	pixels.filter(.kind == .red)

	# `.m()` is a method, `.x` alone is a field
	# a step using `$` (a call, an `if`, a block) is evaluated in place with `$` bound
	# thus we have clojure-like threading
	"threading"
		|> wrap("[", $, "]")
		or log_errors("foo", $)
	"hello" |> $ + " world"
	[2 4 6 8] |> if $.len() > 0 { print(true) }

	# a void step yields `$`
	"tap" |> print($) |> .upper()

	# `$` is mutable over a temporary head or a lent `mut xs`
	v := [3 1 2] |> .push(4) |> .sort()
	mut xs |> .push(4) |> .sort()
	xs |> .push(4) # error: pipe from `mut xs`
	# a fn literal's `$` is `mut` if its param is
	entities.each { $.pos += $.vel }

	# any errors in the pipeline flow directly to an `or`
	"error-only pipes"
		|> .upper()
		or handler($)

	# any expression can be used as a pipeline step, including blocks
	# for convenience, in blocks `$` is bound to the passed-in params as if they were a function
	result := "error-only pipes with block"
		|> {
			idk($)
		}
		|> {
			log.info("stuff and things: {$}")
			:block_done
		}
		|> fn {
			assert!($ == true)
			log.info("this is an _actual_ function")
			:fn_done
		}
		or {
			eprint($)
			return $
		}
	assert!(result == :fn_done)
	config := os.env("config_path")
		|> read_file?
		|> parse?
		or {
			log.warn("Config load failed: {$}. Using default.")
			default_config()
		}
	"gtfo" |> process or { panic!("uh oh...") }
	"err binding" |> raise_err |> or { log.error($) }

	# a pipeline is a try scope, a `?` in any step or the head goes to its `or`
	# without an `or`, or inside a nested `fn`, `?` returns as usual
	text := path |> { read($)? } or default()

	# a wrapped head is a plain value, unwrap it first
	maybe |> double # error: `double` takes `int`, not `?int`
	maybe? |> double or 0

	# you can name the param when nesting to avoid ambiguity
	"foo" |> fn (outer) {
		outer |> fn (inner) {
			log.debug("inner: {inner}, outer: {outer}")
		}
		assert!(outer == $)
	}

	# or you can cache the `$`
	"foo" |> {
		outer := $
		outer |> {
			inner := $
			log.debug("inner: {inner}, outer: {outer}")
		}
		assert!(outer == $)
	}

	# all together now (all together now!)
	result := data
		|> validate
		|> transform(4, $.name)?
		|> filter($ > 0)
		|> send?
		|> wrap("[", $, "]")
		|> {
			log.info("saving {$}...")
			save($)?
		}
		or log($)

	formatted := name
		|> .upper()
		|> wrap("[", $, "]")
		|> log(level = :info, $)

	# pipeline functions

	# a pipeline is a composition of stages

	# a fn head composes the stages into a single fn
	slugify :: string.trim |> .lower() |> .replace(" ", "-")
	assert!(slugify(" Hello World ") == "hello-world")

	# a non-fn head immediately applies the stages to the input
	" foo-bar " |> .trim() |> .upper() |> .replace("-", "_") # "FOO_BAR"

	# fn literals chain by the same rule
	f :: fn(x: int) (int, int) { (x, x) } |> fn(x: int, y: int) Point { Point.{ x, y } }
	assert!(f(2) == Point.{ 2, 2 })

	# compositions are expressions
	nums.map(double |> negate)

	# annotations may be provided when desired, as with any other binding
	slugify : fn(string) string : .trim() |> .lower() |> .replace(" ", "-")

	# when a stage needs a parameter by name, write the fn out and pipe from the param
	# TODO: revisit, because I can see ways to make this more ergonomic like it was originally
	count_letters :: fn(s: string) int {
		s |> .lower() |> uniq |> .replace("[^A-Za-z]", "") |> .len() |> {
			log.info("called count_letters with {s}, and it has {$} unique letters")
			$
		}
	}
	assert!(count_letters("hi, mom!") == 4)

	## with

	# `with` puts a subject's members in scope as bare names
	with p := Particle.{}
	pos = Vec3.{ 0, 1, 0 }
	vel.y += 9.8
	spawn()

	# a block scopes it and yields the block
	n := with p { pos.len() }
	with req do header("x", "1")

	# it's a binding qualifier like `mut`, and can go wherever a name is bound
	update :: fn(with mut self; dt: f32) { pos += vel * dt }
	loop with mut e in entities { pos += vel * dt }
	with a, b { }

	# works with anything with members
	with math { sin(x) + cos(x) }

	# locals win, and two subjects supplying one name is an error where it's used
	# `p.x` always works on a named subject

	# `=` overrides an existing binding, and puts the old value back on every exit from the scope
	with cfg.verbose = true { run() }

	## metaprogramming

	# compile-time eval with comp

	# takes any expression
	PI :: comp 22.0 / 7.0
	VERSION :: comp git.current_sha()

	# including if and match expressions
	PLATFORM_DEFAULT :: comp if BUILD_OS == :windows { "\\r\\n" } else { "\\n" }

	# `-D foo=bar` defines, read back with config
	# `-D name` alone is "true", unset is none
	DAY :: comp config("day") or "01"

	# embedded resources
	image :: comp fs.read_bytes("assets/cats.png")?
	shader :: comp fs.read("shaders/urmom.glsl")?

	# or block expressions
	VERSION_INFO :: comp {
		sha := git.head_sha()
		branch := git.current_branch()
		"{branch}@{sha[0..7]}"
	}
	CONFIG :: comp {
		raw := fs.read("build.toml")?
		toml.parse(raw)?
	}
	comp {
		# for comptime assertions failure is a compile error
		assert! max_connections > 0 && max_connections <= 65535
	}

	# params in `[]` are comptime types/values
	first[T] :: fn(xs: []T) ?T {
		if xs.len() == 0 { none } else { xs[0] }
	}
	# a value param names the type it holds, and callers pass it positionally
	repeat[T; N: int] :: fn(x: T) [N]T { ... }
	Matrix[R, C: int] :: struct { cells: [R][C]float }
	threes := repeat[int, 3](0)
	# generics can have trait guards
	max[T: Cmp] :: fn(a: T, b: T) T {
		if a > b { a } else { b }
	}

	# a `where` clause guards params
	Pair[T] :: struct { a: T, b: T }
	Pair[T] :< {
		sum :: fn(self) T where T: Add { self.a + self.b }
	}

	## annotations

	# an annotation is a comptime known value attached with @
	# they don't do anything on their own but may be read back through reflection

	# atoms make great tags
	@:awesome
	kickflip :: fn() {}
	Foo :: struct { bar: int @:awesome }

	# structs may be used to associate payloads with annotations
	deprecated :: struct { reason: string }
	@deprecated.{"use speak()"}
	pub yell :: fn() string { ... }

	# a struct type in annotation position denotes its zero value (`@foo` -> `@foo.{}`)
	@deprecated
	pub bellow :: fn() string { ... }

	# comptime values may be used too
	strict :: deprecated.{"use speak()"}
	@strict
	pub shout :: fn() string { ... }

	# blessed builtins are just consts in core
	# pub required :: ()
	Player :: struct { name: string @required }

	# `@nozero` requires a type to be explicitly initialized
	@nozero
	Handle :: struct { fd: int }
	h: Handle # declares an empty slot, error to read until every path assigns it
	if ok { h = Handle.{ fd = 1 } } else { h = Handle.{ fd = 2 } }
	print(h.fd) # fine, both arms assigned it

	# annotations attach to definitions and struct fields
	GetProc :: @c fn(name: cstr) ptr

	# `test! "name" { ... }` is the usual way to write a test
	# it expands to `@test name :: fn() !() {}`, so `?` works inside
	test! "trims edges" { assert! trim(" hi ") == "hi" }

	# `@test` is the underlying annotation, needed for fields `test!` doesn't expose (like `skip`)
	# they get stripped from normal builds, and are run by `oi test`
	# a test returns `()`, `?()`, or `!()`
	# pub test :: struct { name: string = "", skip: bool = false }
	@test trims_edges :: fn() { assert! trim(" hi ") == "hi" }
	@test.{"trims nothing", skip = true}
	trims_empty :: fn() { assert! trim("") == "" }

	# tests may be tagged with atoms
	# `oi test :slow` runs only the tests so tagged
	@test @:slow @:live
	parses_big :: fn() { assert! parse(big_input).ok }

	# `def(x)` is one definition, `defs(note)` is every one carrying `note`
	comp loop d in defs(deprecated) { print(d.name.str()) } # yell, bellow
	# `.note[T]()` reads a note back as a `T`, or `none`
	if dep := def(yell).note[deprecated]() { print(dep.reason) }
	# a marker has no payload, so test for it in `.notes`
	comp assert! def(Handle).notes.contains(nozero)

	## macros

	# a macro is a comptime fn over `Ast`, defined with `name! :: fn`
	# macros end in a !, which suspends normal parsing and collects the body
	# args arrive as parsed `Ast` by default

	# quasi-quote evals to `Ast`
	# paired backticks around valid Oi
	q := `2 + 2`
	# quotes work in any comptime code, so plain helper fns can build Ast for a macro
	double :: fn(e: Ast) Ast { `%e * 2` }

	# %name unquotes a comptime value, %{expr} unquotes an expression
	n := 2
	doubled := `%n + %{compute_rhs()}`

	# %{..xs} spreads an []Ast across a sequence position (call args, array elems, statements, match arms)
	args := [`1`, `2`, `3`]
	ast := `sum(%{..args})`

	# names in `use` and notes take unquotes too
	algo := `hash.sha256`
	imp := `use %algo`
	noted := `@%note %name :: fn() {}`

	# quotes may nest inside unquotes
	dub! :: fn(x: Ast) Ast { `1 + %{`%x * 2`}` }

	# quotes are bidirectional
	match expr {
		`foo(%x, %y)` => swap_args(x, y),
		_ => expr,
	}

	# a trait default reflecting on `def(Self)` covers most derives (see `ToJson` in core/json)
	# a macro is for new defs beside the type
	derive! :: fn(input: Ast) Ast {
		name := input.name
		getters := loop f in input.items {
			get := ident("get_{f.name}")
			`%get :: fn(self) %{f.typ} { self.%{f.name} }`
		}
		`%input
		%name :< { %{..getters} }`
	}

	# `@name!` runs a macro on the following expression
	@derive!
	Point :: struct { x: int, y: int }
	assert! Point.{ 1, 2 }.get_y() == 2

	# inline calls
	dbg!(count_letters("hi, mom!"))

	# paren-less statement form. the argument runs to end of statement, parenthesize to compose
	assert! foo.bar() == 5

	# a Tokens param opts a macro into the raw stream, for embedded DSLs whose bodies aren't valid Oi
	sql! :: fn(body: Tokens) Ast { ... }
	sql! { SELECT * FROM users WHERE id = %id AND n > %{a.b + 1} }

	# `parse` reads Oi source as an `Ast`, for codegen from strings and files
	schema :: comp parse(fs.read("schema.oi")?)

	# `def` looks up the definition a name refers to, so a macro can build from another type
	cols! :: fn(t: Ast) Ast {
		fs: []Ast = []
		loop f in def(t).items {
			fs << `%{f.name}: []%{f.typ}`
		}
		n := ident(t.str() + "Cols")
		`%n :: struct { %{..fs} }`
	}
	cols!(Point) # PointCols :: struct { x: []int, y: []int }
	PointCols :: struct {
		comp loop f in def(Point).items { %{f.name}: []%{f.typ} }
	} # same, no macro
	Axis :: enum {
		comp loop f in def(Point).items do %{f.name}
	} # .x, .y
	# at file scope, `comp loop` and `comp if` emit items
	comp loop name, i in [`one`, `two`] {
		%{name} :: fn() int { %i + 1 }
	}

	# reflection in comp
	# `comp` on a control form runs the header at comptime and leaves the body to runtime
	# that is, `comp loop` is not the same as `comp { loop .. }`, which is is fully comptime
	debug_print[T] :: fn(value: T) {
		comp loop field in def(T).items {
			print("{field.name} = {value.(field.name)}")
		}
	}
	axis_name :: fn(a: Axis) string {
		match a {
			comp loop v in def(Axis).items {
				Axis.%{v} => v.str()
			}
		}
	}

	# conditional compilation
	log :: fn(msg: string) {
		comp if BUILD_MODE == :debug {
			eprintln(msg)
		}
	}
}

# main may also specify any of these return types: (), !, E!, ?
# a `?` its return type cannot carry panics
# main :: fn() ! { serve(load_config("app.oi")?) }

## context

# every fn body has an implicit `ctx: core::Context`, a mutable copy of the caller's
Context :: struct {
	# every heap byte: buffers, strings, maps, `^T`, closure envs
	alloc: Alloc
	# per-thread arena, `ctx.temp.free_all()` once a frame
	temp: Alloc
	# `log.info(..)` forwards here. default: stderr, level filter
	log: Logger
	# assert!/panic!/oob. default prints and aborts
	panic: fn(msg: string, at: Src)
	# seeded per thread, `rand.int()` reads it
	rand: Rng
	# 0 in main
	thread: int
}

# a call passes the innermost binding
frame :: fn() {
	# write to the fn's copy
	ctx.alloc = arena()
	update()
	# or shadow, gone once the block exits
	ctx :: .{ ..ctx, log = quiet }
	draw()
}
# custom ctx types embed `Context`
GameCtx :: struct { Context, world: ^World, dt: float }

# functions can specify a ctx type with `@ctx`
@ctx(GameCtx)
step :: fn() { ctx.world.tick(ctx.dt) }

tick :: fn() {
	ctx : GameCtx = .{ Context = ctx, world = &w, dt = 0.016 }
	step()
	# a plain fn gets the embedded Context
	draw()
	# a closure takes the narrowest ctx its body needs, here `GameCtx`
	xs.each(fn(x: int) { ctx.world.add(x) })
}

# contextless: no ctx param, so no `ctx`, no allocation, no ctx-taking calls, no logger, etc.
@ctx(none)
hash :: fn(x: int) int { x * 31 }

# fns C calls take/pass no ctx, instead getting the thread's root context
@export on_tick :: fn(dt: f32) { ctx.thread }

## core

# these are plain fns, interpolation happens in the lexer
print(value) # stdout, with newline
write(value) # stdout, no newline
eprint(value) # stderr, with newline
ewrite(value) # stderr, no newline

# these need source text or the AST, so they are macros
dbg! :: fn(expr)
assert! :: fn(expr, msg: string?)
panic! :: fn(msg: string?)
todo! :: fn()
unreachable! :: fn(msg: string?)
src! :: fn() Src # the call site

## stdlib
```
