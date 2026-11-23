//! OPC UA JSON encoding for admitted dynamic bodies.

use std::io::{Cursor, Read};
use struson::reader::ReaderSettings;

use crate::{json::*, ByteString, Error, NodeId};

use super::ExtensionObject;

impl JsonEncodable for ExtensionObject {
    fn encode(
        &self,
        stream: &mut JsonStreamWriter<&mut dyn std::io::Write>,
        ctx: &crate::Context<'_>,
    ) -> super::EncodingResult<()> {
        let Some(body) = &self.body else {
            stream.null_value()?;
            return Ok(());
        };

        let type_id = body.json_type_id();

        let id = type_id.try_resolve(ctx.namespaces()).ok_or_else(|| {
            Error::encoding(format!("Missing namespace for encoding ID: {type_id}"))
        })?;

        stream.begin_object()?;

        stream.name("UaTypeId")?;
        JsonEncodable::encode(id.as_ref(), stream, ctx)?;

        if let Some(encoding) = body.override_encoding() {
            match encoding {
                crate::BuiltInDataEncoding::Binary => {
                    stream.name("UaEncoding")?;
                    stream.number_value(1)?;
                }
                crate::BuiltInDataEncoding::XML => {
                    stream.name("UaEncoding")?;
                    stream.number_value(2)?;
                }
                crate::BuiltInDataEncoding::JSON => (),
            }
        }

        stream.name("UaBody")?;
        body.encode_json(stream, ctx)?;

        stream.end_object()?;

        Ok(())
    }
}

impl JsonDecodable for ExtensionObject {
    fn decode(
        stream: &mut JsonStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> super::EncodingResult<Self> {
        let _depth = ctx.options().depth_lock()?;
        if stream.peek()? == ValueType::Null {
            stream.next_null()?;
            return Ok(Self::null());
        }
        let mut type_id: Option<crate::admission::Decoded<NodeId>> = None;
        let mut encoding: Option<u32> = None;
        let mut raw_body = None;
        let mut raw_string_body: Option<crate::admission::Decoded<String>> = None;
        let mut body = None;
        let mut body_seen = false;
        stream.begin_object()?;
        while stream.has_next()? {
            match stream.next_name()? {
                "UaTypeId" => {
                    if type_id.is_some() {
                        return Err(Error::decoding("Duplicate extension object type ID"));
                    }
                    let scope = ctx.allocation_scope()?;
                    let value = NodeId::decode(stream, &ctx.with_decode_scope(&scope))?;
                    type_id = Some(scope.finish(value));
                }
                "UaEncoding" => {
                    if encoding.is_some() {
                        return Err(Error::decoding("Duplicate extension object encoding"));
                    }
                    encoding = Some(u32::decode(stream, ctx)?);
                }
                "UaBody" => {
                    if body_seen {
                        return Err(Error::decoding("Duplicate extension object body"));
                    }
                    body_seen = true;
                    match stream.peek()? {
                        ValueType::Object => {
                            if encoding.is_some_and(|value| value != 0) {
                                return Err(Error::decoding("Object body requires JSON encoding"));
                            }
                            if let Some(type_id) = &type_id {
                                body = Some(ctx.load_from_json(type_id, stream)?);
                            } else {
                                raw_body = Some(consume_raw_value(stream, ctx)?);
                            }
                        }
                        _ => {
                            let scope = ctx.allocation_scope()?;
                            let value = String::decode(stream, &ctx.with_decode_scope(&scope))?;
                            raw_string_body = Some(scope.finish(value));
                        }
                    }
                }
                _ => stream.skip_value()?,
            }
        }
        stream.end_object()?;
        let type_id = type_id.ok_or_else(|| Error::decoding("Missing extension object type ID"))?;
        let encoding = encoding.unwrap_or_default();
        if let Some(body) = body {
            if encoding != 0 {
                return Err(Error::decoding("Object body requires JSON encoding"));
            }
            return Ok(body);
        }
        if let Some(raw_body) = raw_body {
            if encoding != 0 {
                return Err(Error::decoding("Object body requires JSON encoding"));
            }
            let mut cursor = Cursor::new(raw_body.as_slice());
            let mut inner_stream = JsonStreamReader::new_custom(
                &mut cursor as &mut dyn Read,
                ReaderSettings {
                    restrict_number_values: false,
                    ..ReaderSettings::default()
                },
            );
            return ctx.load_from_json(&type_id, &mut inner_stream);
        }
        let string_body =
            raw_string_body.ok_or_else(|| Error::decoding("Missing extension object body"))?;
        match encoding {
            1 => {
                let scope = ctx.allocation_scope()?;
                let bytes = ByteString::decode_base64(
                    string_body,
                    &scope,
                    ctx.options().max_byte_string_length,
                )?;
                let bytes = scope.finish(bytes);
                let mut cursor = Cursor::new(bytes.as_ref().as_ref());
                ctx.load_from_binary(&type_id, &mut cursor as &mut dyn Read, Some(bytes.len()))
            }
            2 => {
                #[cfg(feature = "xml")]
                {
                    let mut cursor = Cursor::new(string_body.as_bytes());
                    let mut inner_stream = opcua_xml::encoding::reader::XmlStreamReader::new(
                        &mut cursor as &mut dyn Read,
                    );
                    if let Some(name) = crate::xml::enter_first_tag(&mut inner_stream, ctx)? {
                        ctx.load_from_xml(&type_id, &mut inner_stream, &name)
                    } else {
                        Ok(Self::null())
                    }
                }
                #[cfg(not(feature = "xml"))]
                {
                    Self::build(ctx.allocation_scope()?, |scope| {
                        let encoding_id = type_id.try_clone(scope)?;
                        let raw = scope.adopt(string_body.map(String::into_bytes))?;
                        Ok(crate::XmlBody::new(raw, encoding_id, String::new()))
                    })
                }
            }
            _ => Err(Error::decoding(
                "String body requires binary or XML encoding",
            )),
        }
    }
}
