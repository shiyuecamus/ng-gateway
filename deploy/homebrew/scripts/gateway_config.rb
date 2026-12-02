require "json"
require "pathname"

# Render the packaged TOML value before the Formula writes the first configuration.
module NgGatewayHomebrewConfig
  VALIDATOR_PLACEHOLDER = '"{{XSD_VALIDATOR_PATH}}"'.freeze

  def self.render(template, validator_path)
    unless Pathname.new(validator_path).absolute?
      raise ArgumentError, "The packaged XSD validator path must be absolute"
    end
    unless template.scan(VALIDATOR_PLACEHOLDER).length == 1
      raise ArgumentError, "Expected exactly one quoted XSD validator placeholder"
    end

    # JSON basic escapes also apply to TOML strings. TOML additionally requires
    # escaping DEL, which JSON permits to appear literally.
    literal = JSON.generate(validator_path).gsub("\u007f") { '\u007F' }
    template.sub(VALIDATOR_PLACEHOLDER) { literal }
  end
end
