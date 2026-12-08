require 'erb'
require 'yaml'

# The converge runs inside the Kitchen container, so an environment variable on
# the runner reaches it only if the driver puts it into the container. The
# release lookup reads GITHUB_TOKEN and the anonymous API quota is shared
# between every workflow behind the same egress address, so a dropped
# forwarding turns a green kitchen run into a flaky 403.
describe 'Kitchen configuration' do
  let(:path) { File.expand_path('../.kitchen.yml', __dir__) }

  around do |example|
    token = ENV.fetch('GITHUB_TOKEN', nil)
    ENV['GITHUB_TOKEN'] = 'kitchen-token'
    begin
      example.run
    ensure
      token.nil? ? ENV.delete('GITHUB_TOKEN') : ENV['GITHUB_TOKEN'] = token
    end
  end

  it 'hands the GitHub token to the converge container' do
    erb = ERB.new(File.read(path))
    erb.filename = path
    config = YAML.safe_load(erb.result, aliases: true)

    # The Docker API takes Env as an array of "KEY=value" strings; a mapping
    # here fails container creation with a JSON unmarshal error.
    expect(config.dig('driver', 'env')).to include('GITHUB_TOKEN=kitchen-token')
  end
end
