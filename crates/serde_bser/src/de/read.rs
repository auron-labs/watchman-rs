/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;

pub trait DeRead<'de> {
    /// Peek the next byte. It is returned again by `next_bytes` unless
    /// discarded.
    fn peek(&mut self) -> io::Result<u8>;
    /// Number of bytes consumed so far, not counting a peeked byte.
    fn read_count(&self) -> usize;
    /// Discard the peeked byte.
    fn discard(&mut self);
    /// Read the next `len` bytes, including a peeked byte that has not been
    /// discarded.
    fn next_bytes<'s>(
        &'s mut self,
        len: usize,
        scratch: &'s mut Vec<u8>,
    ) -> io::Result<Reference<'de, 's, [u8]>>;
}

pub struct SliceRead<'a> {
    slice: &'a [u8],
    index: usize,
}

impl<'a> SliceRead<'a> {
    pub fn new(slice: &'a [u8]) -> Self {
        SliceRead { slice, index: 0 }
    }
}

pub struct IoRead<R>
where
    R: io::Read,
{
    reader: R,
    read_count: usize,
    /// Temporary storage of peeked byte.
    peeked: Option<u8>,
}

impl<R> IoRead<R>
where
    R: io::Read,
{
    pub fn new(reader: R) -> Self {
        IoRead {
            reader,
            read_count: 0,
            peeked: None,
        }
    }
}

fn eof(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, format!("eof while {what}"))
}

impl<'a> DeRead<'a> for SliceRead<'a> {
    fn peek(&mut self) -> io::Result<u8> {
        self.slice
            .get(self.index)
            .copied()
            .ok_or_else(|| eof("peeking next byte"))
    }

    #[inline]
    fn read_count(&self) -> usize {
        self.index
    }

    #[inline]
    fn discard(&mut self) {
        self.index += 1;
    }

    fn next_bytes<'s>(
        &'s mut self,
        len: usize,
        _scratch: &'s mut Vec<u8>,
    ) -> io::Result<Reference<'a, 's, [u8]>> {
        // BSER has no escaping or anything similar, so just go ahead and return
        // a reference to the bytes.
        let end = self
            .index
            .checked_add(len)
            .filter(|&end| end <= self.slice.len())
            .ok_or_else(|| eof("parsing bytes/string"))?;
        let borrowed = &self.slice[self.index..end];
        self.index = end;
        Ok(Reference::Borrowed(borrowed))
    }
}

impl<'de, R> DeRead<'de> for IoRead<R>
where
    R: io::Read,
{
    fn peek(&mut self) -> io::Result<u8> {
        if let Some(peeked) = self.peeked {
            Ok(peeked)
        } else {
            let mut buffer = [0; 1];
            self.reader.read_exact(&mut buffer)?;
            self.peeked = Some(buffer[0]);
            self.read_count += 1;
            Ok(buffer[0])
        }
    }

    #[inline]
    fn read_count(&self) -> usize {
        match self.peeked {
            Some(_) => self.read_count - 1,
            None => self.read_count,
        }
    }

    #[inline]
    fn discard(&mut self) {
        self.peeked = None;
    }

    fn next_bytes<'s>(
        &'s mut self,
        len: usize,
        scratch: &'s mut Vec<u8>,
    ) -> io::Result<Reference<'de, 's, [u8]>> {
        scratch.resize(len, 0);
        let mut idx = 0;
        if self.peeked.is_some() {
            idx += 1;
        }
        if idx < len {
            self.reader.read_exact(&mut scratch[idx..len])?;
            self.read_count += len - idx;
        }
        if let Some(peeked) = self.peeked.take() {
            scratch[0] = peeked;
        }
        Ok(Reference::Copied(&scratch[0..len]))
    }
}

#[derive(Debug)]
pub enum Reference<'b, 'c, T: ?Sized> {
    Borrowed(&'b T),
    Copied(&'c T),
}

impl<'b, 'c, T> Reference<'b, 'c, T>
where
    T: ?Sized,
{
    pub fn get_ref<'a>(&self) -> &'a T
    where
        'b: 'a,
        'c: 'a,
    {
        match *self {
            Reference::Borrowed(borrowed) => borrowed,
            Reference::Copied(copied) => copied,
        }
    }
}
