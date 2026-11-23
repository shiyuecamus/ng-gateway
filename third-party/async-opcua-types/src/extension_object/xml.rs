//! OPC UA XML encoding for admitted dynamic bodies.

use quick_xml::events::Event;

use std::io::{Read, Write};
use {crate::xml::encoding::*, crate::ByteString, crate::Context, crate::Error, crate::NodeId};

use super::ExtensionObject;

impl XmlType for ExtensionObject {
    const TAG: &'static str = "ExtensionObject";
}

impl XmlEncodable for ExtensionObject {
    fn encode(
        &self,
        writer: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        ctx: &crate::Context<'_>,
    ) -> super::EncodingResult<()> {
        let Some(body) = &self.body else {
            // An empty extension object is legal, meaning a null value.
            return Ok(());
        };
        let type_id = body.xml_type_id();
        let id = type_id.try_resolve(ctx.namespaces()).ok_or_else(|| {
            Error::encoding(format!("Missing namespace for encoding ID: {type_id}"))
        })?;

        writer.encode_child("TypeId", id.as_ref(), ctx)?;
        writer.write_start("Body")?;
        writer.write_start(body.xml_tag_name())?;
        body.encode_xml(writer, ctx)?;
        writer.write_end(body.xml_tag_name())?;
        writer.write_end("Body")?;

        Ok(())
    }
}

impl XmlDecodable for ExtensionObject {
    fn decode(
        read: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
        ctx: &Context<'_>,
    ) -> Result<Self, Error> {
        let mut type_id = None;
        let mut body = None;
        read.iter_children(
            |key, reader, ctx| {
                match key.as_str() {
                    "TypeId" => type_id = Some(NodeId::decode(reader, ctx)?),
                    "Body" => {
                        // First, read the top level element.
                        let top_level =
                            loop {
                                match reader.next_event()? {
                                    Event::Start(s) => break s,
                                    Event::End(_) => {
                                        return Ok(()); // End of the body itself
                                    }
                                    Event::Eof => return Err(
                                        opcua_xml::encoding::reader::XmlReadError::UnexpectedEof
                                            .into(),
                                    ),
                                    _ => (),
                                }
                            };
                        let Some(type_id) = type_id.take() else {
                            return Err(Error::decoding("Missing type ID in extension object"));
                        };

                        if top_level.local_name().as_ref() == "ByteString" {
                            // If it's a bytestring, decode it as a binary body.
                            let val = ByteString::decode(reader, ctx)?;
                            if let Some(raw) = val.value {
                                let len = raw.len();
                                let mut cursor = std::io::Cursor::new(raw);
                                body =
                                    Some(ctx.load_from_binary(&type_id, &mut cursor, Some(len))?);
                            }
                        } else {
                            let local_name = top_level.local_name();
                            let name = local_name.as_ref().to_owned();
                            // Decode from XML.
                            body = Some(ctx.load_from_xml(&type_id, reader, &name)?);
                        }
                        // Read to the end of the body.
                        reader.skip_value()?;
                    }
                    _ => reader.skip_value()?,
                };
                Ok(())
            },
            ctx,
        )?;
        Ok(body.unwrap_or_else(ExtensionObject::null))
    }
}
