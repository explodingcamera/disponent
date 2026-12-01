disponent::declare! {
    enum Wrapper<T: Make> {
        #[fallback]
        Value(T),
    }

    trait Make {
        fn make() -> Self where Self: Default;
    }
}

fn main() {}
