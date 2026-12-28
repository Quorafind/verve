//! 大幅页面每次只暂存一个字段。使用 Take 限定边界，不能读入下一条消息。
//! 帧中只有自有字符串、数值、枚举、序列和图块。禁止借用临时缓冲区。
use serde::de::DeserializeOwned;
use std::io::{self, Read};

use super::invalid;

// 选择框全部标签总共至多 2 MiB。单个图块与输入框都不超过 256 KiB。
const MAX_FIELD: usize = 2 << 20;

struct Fields<R> {
    input: io::Take<R>,
    scratch: Vec<u8>,
}

impl<'de, R: Read + 'de> postcard::de_flavors::Flavor<'de> for Fields<R> {
    type Remainder = u64;
    type Source = R;

    fn pop(&mut self) -> postcard::Result<u8> {
        let mut byte = [0; 1];
        self.input
            .read_exact(&mut byte)
            .map_err(|_| postcard::Error::DeserializeUnexpectedEnd)?;
        Ok(byte[0])
    }

    fn try_take_n(&mut self, _: usize) -> postcard::Result<&'de [u8]> {
        Err(postcard::Error::DeserializeUnexpectedEnd)
    }

    fn try_take_n_temp<'a>(&'a mut self, n: usize) -> postcard::Result<&'a [u8]>
    where
        'de: 'a,
    {
        if n > MAX_FIELD || n as u64 > self.input.limit() {
            return Err(postcard::Error::DeserializeUnexpectedEnd);
        }
        if self.scratch.len() < n {
            self.scratch.resize(n, 0);
        }
        let field = &mut self.scratch[..n];
        self.input
            .read_exact(field)
            .map_err(|_| postcard::Error::DeserializeUnexpectedEnd)?;
        Ok(field)
    }

    fn finalize(self) -> postcard::Result<u64> {
        Ok(self.input.limit())
    }
}

pub(super) fn read<M: DeserializeOwned>(reader: &mut impl Read, length: usize) -> io::Result<M> {
    let fields = Fields {
        input: reader.take(length as u64),
        scratch: Vec::new(),
    };
    let mut decoder = postcard::Deserializer::from_flavor(fields);
    let message =
        M::deserialize(&mut decoder).map_err(|_| invalid("invalid streamed renderer frame"))?;
    if decoder.finalize() != Ok(0) {
        return Err(invalid("unexpected trailing frame data"));
    }
    Ok(message)
}
