use std::{
    collections::VecDeque,
    future::Future,
    mem::MaybeUninit,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{ready, Context, Poll},
    time::Duration,
};

use wasm_bindgen_futures::{
    js_sys::Promise,
    wasm_bindgen::{JsCast, JsValue},
    JsFuture,
};
use web_sys::{
    js_sys::Uint8Array, UsbControlTransferParameters, UsbDevice, UsbInTransferResult,
    UsbOutTransferResult,
};

use crate::{
    bitset::EndpointBitSet,
    descriptors::{
        ConfigurationDescriptor, DeviceDescriptor, EndpointDescriptor,
        DESCRIPTOR_TYPE_CONFIGURATION, DESCRIPTOR_TYPE_DEVICE,
    },
    transfer::{
        Buffer, Completion, ControlIn, ControlOut, ControlType, Direction, Recipient, TransferError,
    },
    DeviceInfo, Error, ErrorKind, MaybeFuture, Speed,
};

use super::{
    js_value_to_error, js_value_to_transfer_error, webusb_status_to_nusb_transfer_error,
    SingleThreaded, WebFuture,
};

impl From<ControlType> for web_sys::UsbRequestType {
    fn from(value: ControlType) -> Self {
        match value {
            ControlType::Standard => web_sys::UsbRequestType::Standard,
            ControlType::Class => web_sys::UsbRequestType::Class,
            ControlType::Vendor => web_sys::UsbRequestType::Vendor,
        }
    }
}

impl From<Recipient> for web_sys::UsbRecipient {
    fn from(value: Recipient) -> Self {
        match value {
            Recipient::Device => web_sys::UsbRecipient::Device,
            Recipient::Interface => web_sys::UsbRecipient::Interface,
            Recipient::Endpoint => web_sys::UsbRecipient::Endpoint,
            Recipient::Other => web_sys::UsbRecipient::Other,
        }
    }
}

pub(crate) struct WebusbDevice {
    pub device: UsbDevice,
    device_descriptor: DeviceDescriptor,
    config_descriptors: Vec<Vec<u8>>,
}

impl WebusbDevice {
    pub(crate) fn from_device_info(
        d: &DeviceInfo,
    ) -> impl MaybeFuture<Output = Result<Arc<WebusbDevice>, Error>> + use<> {
        Self::from_js(d.device.clone())
    }

    pub fn from_js(
        device: UsbDevice,
    ) -> impl MaybeFuture<Output = Result<Arc<WebusbDevice>, Error>> + use<> {
        WebFuture(async move {
            JsFuture::from(device.open())
                .await
                .map_err(js_value_to_error)?;

            let device_descriptor =
                get_descriptor(&device, DESCRIPTOR_TYPE_DEVICE, 0, 0, 18).await?;

            let device_descriptor = DeviceDescriptor::new(&device_descriptor)
                .ok_or_else(|| Error::new(ErrorKind::Other, "invalid device descriptor"))?;

            let config_descriptors = extract_descriptors(&device).await?;

            #[allow(clippy::arc_with_non_send_sync)]
            Ok(Arc::new(Self {
                device,
                device_descriptor,
                config_descriptors,
            }))
        })
    }

    pub(crate) fn device_descriptor(&self) -> DeviceDescriptor {
        self.device_descriptor.clone()
    }

    pub(crate) fn speed(&self) -> Option<Speed> {
        None
    }

    pub(crate) fn configuration_descriptors(
        &self,
    ) -> impl Iterator<Item = ConfigurationDescriptor<'_>> {
        self.config_descriptors
            .iter()
            .map(|d| ConfigurationDescriptor::new_unchecked(&d[..]))
    }

    pub(crate) fn active_configuration_value(&self) -> u8 {
        self.device
            .configuration()
            .map(|c| c.configuration_value())
            .unwrap_or_default()
    }

    pub(crate) fn set_configuration(
        self: Arc<Self>,
        configuration: u8,
    ) -> impl MaybeFuture<Output = Result<(), Error>> + use<> {
        WebFuture(async move {
            JsFuture::from(self.device.select_configuration(configuration))
                .await
                .map_err(js_value_to_error)
                .map(|_| ())
        })
    }

    pub(crate) fn reset(self: Arc<Self>) -> impl MaybeFuture<Output = Result<(), Error>> + use<> {
        WebFuture(async move {
            JsFuture::from(self.device.reset())
                .await
                .map_err(js_value_to_error)
                .map(|_| ())
        })
    }

    pub(crate) fn claim_interface(
        self: Arc<Self>,
        interface_number: u8,
    ) -> impl MaybeFuture<Output = Result<Arc<WebusbInterface>, Error>> + use<> {
        WebFuture(async move {
            let Some(configuration) = self.device.configuration() else {
                return Err(Error::new(ErrorKind::NotFound, "no active configuration"));
            };

            let Some(interface) = configuration
                .interfaces()
                .into_iter()
                .find(|i| i.interface_number() == interface_number)
            else {
                return Err(Error::new(ErrorKind::NotFound, "interface not found"));
            };

            if interface.claimed() {
                return Err(Error::new(ErrorKind::Busy, "interface already claimed"));
            }

            JsFuture::from(self.device.claim_interface(interface_number))
                .await
                .map_err(js_value_to_error)?;

            #[allow(clippy::arc_with_non_send_sync)]
            Ok(Arc::new(WebusbInterface {
                state: Arc::new(Mutex::new(InterfaceState {
                    alt_setting: 0,
                    endpoints_used: Default::default(),
                })),
                interface_number,
                released: false,
                device: self.clone(),
            }))
        })
    }

    pub(crate) fn detach_and_claim_interface(
        self: Arc<Self>,
        interface_number: u8,
    ) -> impl MaybeFuture<Output = Result<Arc<WebusbInterface>, Error>> + use<> {
        self.claim_interface(interface_number)
    }

    pub fn control_in(
        self: Arc<Self>,
        control: ControlIn,
        _timeout: Duration,
    ) -> impl MaybeFuture<Output = Result<Vec<u8>, TransferError>> + use<> {
        WebFuture(async move {
            let setup = UsbControlTransferParameters::new(
                control.index,
                control.recipient.into(),
                control.request,
                control.control_type.into(),
                control.value,
            );
            let res = JsFuture::from(self.device.control_transfer_in(&setup, control.length))
                .await
                .map_err(js_value_to_transfer_error)?;

            webusb_status_to_nusb_transfer_error(res.status())?;

            let data = res.data().ok_or(TransferError::Unknown(0))?;
            Ok(Uint8Array::new(&data.buffer()).to_vec())
        })
    }

    pub fn control_out(
        self: Arc<Self>,
        control: ControlOut<'_>,
        _timeout: Duration,
    ) -> impl MaybeFuture<Output = Result<(), TransferError>> + use<> {
        let setup = UsbControlTransferParameters::new(
            control.index,
            control.recipient.into(),
            control.request,
            control.control_type.into(),
            control.value,
        );
        // `controlTransferOut` won't accept a view of a `SharedArrayBuffer` linear memory,
        // so expliclity copy to a non-shared `Uint8Array`.
        let data = Uint8Array::from(control.data);
        WebFuture(async move {
            let res = JsFuture::from(
                self.device
                    .control_transfer_out_with_u8_array(&setup, &data)
                    .map_err(js_value_to_transfer_error)?,
            )
            .await
            .map_err(js_value_to_transfer_error)?;
            let res: UsbOutTransferResult = JsCast::unchecked_from_js(res.into());
            webusb_status_to_nusb_transfer_error(res.status())
        })
    }
}

async fn extract_descriptors(device: &UsbDevice) -> Result<Vec<Vec<u8>>, Error> {
    let num_configurations = device.configurations().length() as usize;
    let mut config_descriptors = Vec::with_capacity(num_configurations);

    for i in 0..num_configurations {
        let language_id = 0;
        let desc_type = DESCRIPTOR_TYPE_CONFIGURATION;
        let desc_index = i as u8;

        // Initial read to get just the configuration descriptor with `wTotalLength`
        let data = get_descriptor(device, desc_type, desc_index, language_id, 9).await?;

        let total_len = if let Some(total_len) = data.get(2..4) {
            u16::from_le_bytes(total_len.try_into().unwrap())
        } else {
            continue;
        };

        // Read the full set of descriptors
        let data = get_descriptor(device, desc_type, desc_index, language_id, total_len).await?;

        if ConfigurationDescriptor::new(&data[..]).is_some() {
            config_descriptors.push(data)
        }
    }

    Ok(config_descriptors)
}

async fn get_descriptor(
    device: &UsbDevice,
    desc_type: u8,
    desc_index: u8,
    language_id: u16,
    length: u16,
) -> Result<Vec<u8>, Error> {
    let setup = UsbControlTransferParameters::new(
        language_id,
        web_sys::UsbRecipient::Device,
        0x6, // Get descriptor: https://www.beyondlogic.org/usbnutshell/usb6.shtml#StandardDeviceRequests
        web_sys::UsbRequestType::Standard,
        ((desc_type as u16) << 8) | (desc_index as u16),
    );
    let res = JsFuture::from(device.control_transfer_in(&setup, length))
        .await
        .map_err(js_value_to_error)?;
    let res: UsbInTransferResult = JsCast::unchecked_from_js(res.into());
    let data = res
        .data()
        .ok_or_else(|| Error::new(ErrorKind::Other, "descriptor transfer returned no data"))?;
    Ok(Uint8Array::new(&data.buffer()).to_vec())
}

pub(crate) struct WebusbInterface {
    pub interface_number: u8,
    released: bool,
    pub(crate) device: Arc<WebusbDevice>,
    state: Arc<Mutex<InterfaceState>>,
}

#[derive(Default)]
struct InterfaceState {
    alt_setting: u8,
    endpoints_used: EndpointBitSet,
}

impl WebusbInterface {
    pub fn set_alt_setting(
        self: Arc<Self>,
        alternate_setting: u8,
    ) -> impl MaybeFuture<Output = Result<(), Error>> {
        WebFuture(async move {
            {
                let state = self.state.lock().unwrap();
                if !state.endpoints_used.is_empty() {
                    return Err(Error::new(
                        ErrorKind::Busy,
                        "must drop endpoints before changing alt setting",
                    ));
                }
            }

            JsFuture::from(
                self.device
                    .device
                    .select_alternate_interface(self.interface_number, alternate_setting),
            )
            .await
            .map_err(js_value_to_error)
            .map(|_| ())?;

            {
                let mut state = self.state.lock().unwrap();
                state.alt_setting = alternate_setting;
            }

            Ok(())
        })
    }

    pub fn get_alt_setting(&self) -> u8 {
        self.state.lock().unwrap().alt_setting
    }

    pub fn control_in(
        self: Arc<Self>,
        control: ControlIn,
        _timeout: Duration,
    ) -> impl MaybeFuture<Output = Result<Vec<u8>, TransferError>> + use<> {
        self.device.clone().control_in(control, _timeout)
    }

    pub(crate) fn control_out(
        self: Arc<Self>,
        control: ControlOut<'_>,
        _timeout: Duration,
    ) -> impl MaybeFuture<Output = Result<(), TransferError>> + use<> {
        self.device.clone().control_out(control, _timeout)
    }

    pub fn endpoint(
        self: &Arc<Self>,
        descriptor: EndpointDescriptor,
    ) -> Result<WebusbEndpoint, Error> {
        let address = descriptor.address();
        let max_packet_size = descriptor.max_packet_size();

        let mut state = self.state.lock().unwrap();
        if state.endpoints_used.is_set(address) {
            return Err(Error::new(ErrorKind::Busy, "endpoint already in use"));
        }
        state.endpoints_used.set(address);

        Ok(WebusbEndpoint {
            inner: Arc::new(EndpointInner {
                address,
                interface: self.clone(),
            }),
            max_packet_size,
            pending: VecDeque::new(),
        })
    }

    pub fn release(self: Arc<Self>) -> impl MaybeFuture<Output = Result<(), Error>> {
        WebFuture(async move {
            if let Some(mut this) = Arc::into_inner(self) {
                this.released = true;
                JsFuture::from(this.device.device.release_interface(this.interface_number))
                    .await
                    .map_err(js_value_to_error)?;
                Ok(())
            } else {
                Err(Error::new(ErrorKind::Busy, "interface is still in use"))
            }
        })
    }
}

impl Drop for WebusbInterface {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.device.device.release_interface(self.interface_number);
        }
    }
}

/// One queued transfer.
///
/// WebUSB owns its own buffers in JS land, so unlike the OS-level backends
/// we just hold the user's `Buffer` alongside the `JsFuture` for the in-flight
/// promise.
enum Pending {
    InFlight {
        future: SingleThreaded<JsFuture<JsValue>>,
        buffer: Buffer,
        direction: Direction,
    },
    /// Submission failed synchronously (e.g. validation error or a thrown
    /// exception from the WebUSB API). Returned as a completion when the
    /// caller next polls.
    Failed {
        buffer: Buffer,
        error: TransferError,
    },
}

pub(crate) struct WebusbEndpoint {
    inner: Arc<EndpointInner>,

    pub(crate) max_packet_size: usize,

    /// A queue of pending transfers, expected to complete in order.
    pending: VecDeque<Pending>,
}

struct EndpointInner {
    interface: Arc<WebusbInterface>,
    address: u8,
}

impl WebusbEndpoint {
    pub(crate) fn endpoint_address(&self) -> u8 {
        self.inner.address
    }

    pub(crate) fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Enqueue a transfer that fails immediately with the given error.
    ///
    /// Used by the public `Endpoint::submit` to surface validation errors
    /// through the same completion queue as real transfers.
    pub(crate) fn submit_err(&mut self, buffer: Buffer, error: TransferError) {
        self.pending.push_back(Pending::Failed { buffer, error });
    }

    pub(crate) fn submit(&mut self, buffer: Buffer) {
        let address = self.inner.address;
        let direction = Direction::from_address(address);
        let endpoint_number = address & 0x7F;
        let device = &self.inner.interface.device.device;

        let promise: Promise<JsValue> = match direction {
            Direction::Out => {
                let array = Uint8Array::from(&buffer[..]);
                match device.transfer_out_with_buffer_source(endpoint_number, array.unchecked_ref())
                {
                    Ok(p) => p.unchecked_into(),
                    Err(e) => {
                        log::warn!(
                            "Failed to submit OUT transfer on endpoint {}: {:?}",
                            endpoint_number,
                            e
                        );
                        self.pending.push_back(Pending::Failed {
                            buffer,
                            error: TransferError::Fault,
                        });
                        return;
                    }
                }
            }
            Direction::In => device
                .transfer_in(endpoint_number, buffer.requested_len() as u32)
                .unchecked_into(),
        };

        self.pending.push_back(Pending::InFlight {
            future: SingleThreaded(JsFuture::from(promise)),
            buffer,
            direction,
        });
    }

    #[cfg(feature = "jspi")]
    pub(crate) fn wait_next_complete(&mut self, timeout: Duration) -> Option<Completion> {
        super::jspi::block_on_timeout(
            std::future::poll_fn(|cx| self.poll_next_complete(cx)),
            Some(timeout),
        )
    }

    #[cfg(feature = "jspi")]
    pub(crate) fn cancel_all(&mut self) {
        let interface = &self.inner.interface;
        let device = &interface.device.device;
        let number = interface.interface_number;
        let alt_setting = interface.get_alt_setting();
        let result = super::block_on(async {
            JsFuture::from(device.release_interface(number)).await?;
            JsFuture::from(device.claim_interface(number)).await?;
            if alt_setting != 0 {
                JsFuture::from(device.select_alternate_interface(number, alt_setting)).await?;
            }
            Ok::<_, JsValue>(())
        });
        if let Err(e) = result {
            log::warn!("Failed to cancel transfers: {}", js_value_to_error(e));
        }
    }

    pub(crate) fn poll_next_complete(&mut self, cx: &mut Context) -> Poll<Completion> {
        let head = self
            .pending
            .front_mut()
            .expect("poll_next_complete called with no transfers pending");

        match head {
            Pending::Failed { .. } => {
                let Some(Pending::Failed { buffer, error }) = self.pending.pop_front() else {
                    unreachable!()
                };
                Poll::Ready(Completion {
                    buffer,
                    actual_len: 0,
                    status: Err(error),
                })
            }
            Pending::InFlight { future, .. } => {
                let result = ready!(Pin::new(&mut future.0).poll(cx));
                let Some(Pending::InFlight {
                    buffer, direction, ..
                }) = self.pending.pop_front()
                else {
                    unreachable!()
                };
                Poll::Ready(complete_transfer(buffer, direction, result))
            }
        }
    }

    pub(crate) fn clear_halt(&self) -> impl MaybeFuture<Output = Result<(), Error>> + use<> {
        let device = self.inner.interface.device.clone();
        let endpoint = self.inner.address;
        WebFuture(async move {
            JsFuture::from(device.device.clear_halt(
                match Direction::from_address(endpoint) {
                    Direction::Out => web_sys::UsbDirection::Out,
                    Direction::In => web_sys::UsbDirection::In,
                },
                endpoint & 0x7f,
            ))
            .await
            .map_err(js_value_to_error)
            .map(|_| ())
        })
    }
}

fn complete_transfer(
    mut buffer: Buffer,
    direction: Direction,
    result: Result<JsValue, JsValue>,
) -> Completion {
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            return Completion {
                buffer,
                actual_len: 0,
                status: Err(js_value_to_transfer_error(e)),
            };
        }
    };

    match direction {
        Direction::Out => {
            let result: UsbOutTransferResult = JsCast::unchecked_from_js(result);
            // `buffer.len` is the user-supplied payload length (unchanged from
            // submit). `actual_len` is what the device acknowledged.
            Completion {
                actual_len: result.bytes_written() as usize,
                status: webusb_status_to_nusb_transfer_error(result.status()),
                buffer,
            }
        }
        Direction::In => {
            let result: UsbInTransferResult = JsCast::unchecked_from_js(result);
            let actual_len = if let Some(data) = result.data() {
                let received = Uint8Array::new(&data.buffer());
                let received_len = received.length();
                assert!(
                    received_len <= buffer.capacity,
                    "received length ({}) exceeds buffer capacity ({})",
                    received_len,
                    buffer.capacity
                );
                unsafe {
                    // Safety: Checked above that `received_len` is wthin bounds. Afterwards, `received_len` bytes are initialized.
                    received.copy_to_uninit(std::slice::from_raw_parts_mut(
                        buffer.ptr.cast::<MaybeUninit<u8>>(),
                        received_len as usize,
                    ));
                    buffer.len = received_len;
                }
                received_len as usize
            } else {
                0
            };
            Completion {
                actual_len,
                status: webusb_status_to_nusb_transfer_error(result.status()),
                buffer,
            }
        }
    }
}

impl Drop for EndpointInner {
    fn drop(&mut self) {
        let mut state = self.interface.state.lock().unwrap();
        state.endpoints_used.clear(self.address);
    }
}
