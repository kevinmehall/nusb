use std::{fmt::Debug, iter, mem};

use super::{Buffer, TransferError};

/// One packet of an [`IsoBuffer`].
#[derive(Clone, Copy)]
pub(crate) struct IsoPacket {
    /// The space the packet takes up in the buffer
    pub(crate) requested_len: u32,
    pub(crate) actual_len: u32,
    pub(crate) status: Result<(), TransferError>,
}

/// Buffer for isochronous transfers, allocated with
/// [`Endpoint::allocate`][`crate::Endpoint::allocate`].
///
/// It contains the packets of a transfer, one for each service interval of the endpoint, and their
/// results once the transfer completed. Submit the same buffer again after that, instead of
/// allocating a new one for each transfer.
///
/// * For OUT transfers, write the data of each packet to [`packets_mut`][`Self::packets_mut`]
///   before submitting it. The packets are initially zeroed.
///
/// * For IN transfers, get the received data of each packet from [`packets`][`Self::packets`].
pub struct IsoBuffer {
    /// The space of all packets, without gaps. Always initialized up to its capacity, and `len` and
    /// `requested_len` are the sum of the `requested_len` of the packets.
    pub(crate) data: Buffer,
    pub(crate) packets: Vec<IsoPacket>,
}

impl IsoBuffer {
    pub(crate) fn new(mut data: Buffer, packets: usize, packet_len: usize) -> IsoBuffer {
        data.clear();
        data.extend_fill(data.capacity(), 0);
        let mut buffer = IsoBuffer::from_transfer(data, Vec::with_capacity(packets));
        buffer.set_packet_lens(iter::repeat_n(packet_len, packets));
        buffer
    }

    /// Put the buffer back together after a transfer of its `data`.
    pub(crate) fn from_transfer(mut data: Buffer, packets: Vec<IsoPacket>) -> IsoBuffer {
        data.len = data.requested_len;
        IsoBuffer { data, packets }
    }

    /// Change the number of packets and the length of each, e.g. for a sample rate that isn't a
    /// multiple of the packet rate.
    ///
    /// This doesn't move the data in the buffer, so write the packets of an OUT transfer after it.
    ///
    /// ## Panics
    /// * if there are no packets
    /// * if the sum of the lengths exceeds the length the buffer was allocated with
    pub fn set_packet_lens(&mut self, packet_lens: impl IntoIterator<Item = usize>) {
        let mut sum = 0;
        self.packets.clear();
        self.packets.extend(packet_lens.into_iter().map(|len| {
            assert!(
                len <= self.data.capacity() - sum,
                "packets exceed the capacity of the buffer"
            );
            sum += len;
            IsoPacket {
                // Can't truncate, as the capacity is stored as `u32`.
                requested_len: len as u32,
                actual_len: 0,
                status: Ok(()),
            }
        }));
        assert!(!self.packets.is_empty(), "the buffer must have packets");
        self.data.len = sum as u32;
        self.data.requested_len = sum as u32;
    }

    /// The data transferred by each packet, or its error, as packets fail independently of each
    /// other.
    ///
    /// If the transfer failed before getting to a packet, it has the error of the transfer. Before
    /// the buffer is submitted, all packets are empty.
    pub fn packets(&self) -> impl ExactSizeIterator<Item = Result<&[u8], TransferError>> {
        let mut rest = &self.data[..];
        self.packets.iter().map(move |p| {
            let data;
            (data, rest) = rest.split_at(p.requested_len as usize);
            p.status?;
            Ok(&data[..p.actual_len.min(p.requested_len) as usize])
        })
    }

    /// The space of each packet, to write the data of an OUT transfer.
    pub fn packets_mut(&mut self) -> impl ExactSizeIterator<Item = &mut [u8]> {
        let mut rest = &mut self.data[..];
        self.packets.iter().map(move |p| {
            let data;
            (data, rest) = mem::take(&mut rest).split_at_mut(p.requested_len as usize);
            data
        })
    }
}

impl Debug for IsoBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.packets()).finish()
    }
}

/// A completed isochronous transfer.
#[derive(Debug)]
pub struct IsoCompletion {
    /// The transfer buffer, with the result of each packet.
    pub buffer: IsoBuffer,

    /// Status of the transfer as a whole, e.g. if it was cancelled or the device is gone.
    pub status: Result<(), TransferError>,
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_iso_buffer() {
    let mut b = IsoBuffer::new(Buffer::new(12), 3, 4);
    assert!(b.packets_mut().eq([[0; 4]; 3]));
    assert!(b.packets().eq([Ok(&[][..]); 3]));

    b.set_packet_lens([2, 0, 3]);
    for (p, value) in b.packets_mut().zip(1..) {
        p.fill(value);
    }
    assert_eq!(b.data[..], [1, 1, 3, 3, 3]);

    b.packets[0].actual_len = 1;
    b.packets[1].status = Err(TransferError::Fault);
    b.packets[2].actual_len = 3;
    let results = [Ok(&[1][..]), Err(TransferError::Fault), Ok(&[3; 3][..])];
    assert!(b.packets().eq(results));

    // Grows again, and resets the results
    b.set_packet_lens([6, 6]);
    assert!(b.packets().eq([Ok(&[][..]); 2]));
    assert_eq!(b.data[..], [1, 1, 3, 3, 3, 0, 0, 0, 0, 0, 0, 0]);
}
