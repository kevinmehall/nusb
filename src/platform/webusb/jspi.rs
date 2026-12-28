//! Blocking on futures in the browser with JavaScript Promise Integration (JSPI).
//!
//! These suspend the calling wasm stack rather than the thread, so the event loop keeps
//! running. They only work below a `#[wasm_bindgen(jspi)]` export, or in a task spawned
//! from one, and throw a `SuspendError` anywhere else.

use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use wasm_bindgen::prelude::*;
use web_sys::js_sys::{Function, Promise};

use super::SingleThreaded;

#[cfg(target_feature = "atomics")]
compile_error!("the `jspi` feature of nusb can't be used with wasm threads");

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(callback: &Function, millis: f64) -> JsValue;
    #[wasm_bindgen(js_name = clearTimeout)]
    fn clear_timeout(id: &JsValue);
}

#[derive(Default)]
struct Signal {
    woken: Cell<bool>,
    resolve: RefCell<Option<Function>>,
}

struct JspiWaker(SingleThreaded<Signal>);

impl Wake for JspiWaker {
    fn wake(self: Arc<Self>) {
        let signal = &self.0 .0;
        signal.woken.set(true);
        if let Some(resolve) = signal.resolve.take() {
            let _ = resolve.call0(&JsValue::UNDEFINED);
        }
    }
}

/// Run `future` to completion, suspending the wasm stack while it is pending.
///
/// Returns `None` if `timeout` passes first.
#[allow(deprecated)] // JSPI is experimental in wasm-bindgen
pub(crate) fn block_on_timeout<F: Future>(
    future: F,
    timeout: Option<Duration>,
) -> Option<F::Output> {
    let mut future = pin!(future);
    let state = Arc::new(JspiWaker(SingleThreaded(Signal::default())));
    let waker = Waker::from(state.clone());
    let mut cx = Context::from_waker(&waker);
    let signal = &state.0 .0;

    // One timer for the whole wait. It resolves whichever promise is being waited on.
    let mut timer = None;
    let expired = std::rc::Rc::new(Cell::new(false));

    let result = loop {
        signal.woken.set(false);
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            break Some(output);
        }
        if signal.woken.get() {
            continue;
        }
        if expired.get() {
            break None;
        }
        if let (None, Some(timeout)) = (&timer, timeout) {
            let expired = expired.clone();
            let waker = waker.clone();
            let callback = Closure::once(move || {
                expired.set(true);
                waker.wake();
            });
            let id = set_timeout(
                callback.as_ref().unchecked_ref(),
                timeout.as_secs_f64() * 1000.0,
            );
            timer = Some((id, callback));
        }

        let promise = Promise::new(&mut |resolve, _| {
            signal.resolve.replace(Some(resolve.unchecked_into()));
        });
        web_sys::js_sys::futures::jspi_block_on_promise(&promise)
            .expect("this promise is never rejected");
    };

    if let Some((id, _callback)) = timer {
        clear_timeout(&id);
    }
    result
}

/// Run `future` to completion, suspending the wasm stack while it is pending.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    block_on_timeout(future, None).expect("no timeout was set")
}
